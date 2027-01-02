//! Saves and restores a machine again and again while it uses a disk and a network (T9).
//!
//! The guest is the small one of `tests/save_restore_stress.rs` with two more drivers, see
//! `tests/common/stress_io.rs`. So the interrupts and the clocks are checked too. Here is the other
//! side of the devices: a disk that notes each write, and a network that counts the frames. They
//! find what the guest cannot see: a write that is done twice, and one after the save.
//!
//! The steps are those that a user needs: save, copy the disk, and only then continue or end the
//! old VM. The new VM gets the copy.
//!
//! The usual test is short. To run the long one, see `tests/save_restore_stress.rs` for the
//! variables:
//!
//! ```text
//! TIVISOR_STRESS_MOVES=1000 TIVISOR_STRESS_SEED=1 \
//!     cargo test --release --lib io_goes_on_after_each_move_long -- --ignored --nocapture
//! ```

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::os::fd::BorrowedFd;
use std::sync::atomic::AtomicU64;
use std::thread;
use std::time::Instant;

use super::socket::boot;
use super::socket::wait;
use super::socket::{Network, SocketTap, pair};
use super::*;
use crate::bus;
use crate::clock::GuestTime;
use crate::host::Host;
use crate::linux::Kernel;
use crate::machine::{BootSource, Config, End, Machine, MachineError, MachineHandle, SavedVm};
use crate::pci::DeviceState;
use crate::restore::ram_file;
use crate::save::{SaveError, SaveFiles};
use crate::saved::SavedState;
use crate::topology::Topology;
use crate::virtio::blk::{Alignment, Disk, Storage};
use crate::virtio::net::HostTap;
use crate::virtio::{DiskOptions, WriteErrors};
use crate::vmgenid::OnRestore;

#[path = "../../../../tests/common/standstill.rs"]
mod standstill;
#[path = "../../../../tests/common/stress_guest.rs"]
mod stress_guest;
#[path = "../../../../tests/common/stress_io.rs"]
mod stress_io;
use crate::stuck;
use stress_guest::{Board, Counts, Random, Saved, VCPUS};
use stress_io::{
    BATCH, BLOCK, BLOCKS, DISK_SLOT, FLUSHED, NIC_SLOT, NUMBER, REST_FOR_GUEST, REST_FROM_GUEST,
    filling, frame_len,
};

const RAM: u64 = 32 << 20;
const DISK_SIZE: usize = BLOCKS as usize * BLOCK;

/// The number at this place of a block or frame.
fn number_at(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

fn is_filled(data: &[u8], number: u64) -> bool {
    let (words, rest) = data.as_chunks::<8>();
    let filling = filling(number).to_le_bytes();
    rest.is_empty() && words.iter().all(|word| *word == filling)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Runs,
    /// Somebody saves the VM. I/O can still end.
    IsSaved,
    /// The VM has been saved, and nothing may touch the disk any more.
    Stands,
}

/// Whether the next flush stays until somebody saves the VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlushHold {
    No,
    Wanted,
    /// It waits now.
    Waits,
}

/// How long an I/O takes at most in each of its two parts while the VM is saved, if it is slow.
const SLOW: Duration = Duration::from_millis(5);

/// The disk. After a save, another VM can continue with a copy.
#[derive(Debug, Clone)]
struct Medium {
    content: Vec<u8>,
    /// What the flushes have reached. A copy has only this, as after a power failure.
    durable: Vec<u8>,
    /// All writes with a lower number were done once.
    done: u64,
    /// The others that were done.
    later: BTreeSet<u64>,
    phase: Phase,
    /// Whether the I/O takes longer than the pause of the vCPUs while the VM is saved. So often some
    /// has not ended when the device stops, and other requests wait for it.
    is_slow: bool,
    /// At least [`SLOW`], and longer if the last save needed much time to pause the vCPUs.
    slow: Duration,
    /// When each read and write ended since the save began. A flush can be that of the save.
    ended: Vec<Instant>,
    is_flushing: bool,
    hold: FlushHold,
    /// How often the guest has told that flushes have ended.
    flushes: u64,
    mistakes: Vec<String>,
    random: Random,
}

struct Drive(Mutex<Medium>);

impl Drive {
    fn new(seed: u64) -> Arc<Self> {
        Arc::new(Self(Mutex::new(Medium {
            content: vec![0; DISK_SIZE],
            durable: vec![0; DISK_SIZE],
            done: 1,
            later: BTreeSet::new(),
            phase: Phase::Runs,
            is_slow: false,
            slow: SLOW,
            ended: Vec::new(),
            is_flushing: false,
            hold: FlushHold::No,
            flushes: 0,
            mistakes: Vec::new(),
            random: Random::new(seed),
        })))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Medium> {
        self.0.lock().unwrap()
    }

    fn set_phase(&self, phase: Phase) {
        let medium = &mut *self.lock();
        medium.phase = phase;
        medium.hold = FlushHold::No;
        if phase == Phase::IsSaved {
            medium.is_slow = medium.is_flushing || medium.random.below(2) == 0;
            medium.ended.clear();
        }
    }

    /// Copies the disk of a VM that has been saved. The copy has exactly what the VM has written.
    fn copy(&self) -> Arc<Self> {
        let mut copy = self.lock().clone();
        assert_eq!(copy.phase, Phase::Stands);
        assert!(copy.durable == copy.content, "the save has not flushed");
        copy.check();
        copy.phase = Phase::Runs;
        Arc::new(Self(Mutex::new(copy)))
    }

    fn disk(self: &Arc<Self>) -> Disk {
        let file = File::open("/dev/null").unwrap().into();
        let alignment = Alignment {
            memory: 512,
            offset: 512,
        };
        let options = DiskOptions {
            write_errors: WriteErrors::Report,
            ..DiskOptions::default()
        };
        let storage = Arc::clone(self) as _;
        Disk::with_storage(file, storage, DISK_SIZE as u64, alignment, options).unwrap()
    }

    /// Does the I/O of a request. That takes some time before it has an effect, and after that. So a
    /// save often comes in between.
    fn perform<T>(&self, act: impl FnOnce(&mut Medium) -> T) -> T {
        self.wait();
        let mut medium = self.lock();
        medium.must_not_stand();
        let result = act(&mut medium);
        drop(medium);
        self.wait();
        let mut medium = self.lock();
        medium.must_not_stand();
        result
    }

    /// Notes the end of a read or write.
    fn note_end(&self) {
        let medium = &mut *self.lock();
        if medium.phase == Phase::IsSaved {
            medium.ended.push(Instant::now());
        }
    }

    fn wait(&self) {
        let mut medium = self.lock();
        let is_slow = medium.is_slow && medium.phase == Phase::IsSaved;
        let most = match medium.random.below(32) {
            _ if is_slow => medium.slow.as_nanos() as u64,
            0..16 => return,
            16..31 => 100_000,
            _ => 2_000_000,
        };
        let time = Duration::from_nanos(medium.random.below(most));
        drop(medium);
        thread::sleep(time);
    }
}

impl Medium {
    fn must_not_stand(&mut self) {
        if self.phase == Phase::Stands {
            self.mistakes.push("I/O after the save".into());
        }
    }

    fn write(&mut self, data: &[u8], position: usize) {
        let number = number_at(data, 0);
        if data.len() != BLOCK
            || position != (number % BLOCKS) as usize * BLOCK
            || !is_filled(&data[8..], number)
        {
            let len = data.len();
            let mistake = format!("wrong data: number {number}, {len} bytes at {position:#x}");
            self.mistakes.push(mistake);
            return;
        }
        if number < self.done || !self.later.insert(number) {
            self.mistakes.push(format!("write {number} is done twice"));
        }
        // Those of one batch can come in any order.
        if number >= self.done + BATCH {
            let mistake = format!("write {number} comes before {}", self.done);
            self.mistakes.push(mistake);
        }
        while self.later.remove(&self.done) {
            self.done += 1;
        }
        self.content[position..position + BLOCK].copy_from_slice(data);
    }

    /// Fails if a mistake is known, or if a block is not the one that was written last.
    fn check(&self) {
        assert_eq!(self.mistakes, [""; 0]);
        for (block, data) in (0..BLOCKS).zip(self.content.chunks(BLOCK)) {
            let is_here = |number: &u64| number % BLOCKS == block;
            let earlier = self.done.saturating_sub(BLOCKS).max(1)..self.done;
            let last = earlier.chain(self.later.iter().copied()).rfind(is_here);
            let last = last.unwrap_or(0);
            let is_right = number_at(data, 0) == last && is_filled(&data[8..], last);
            assert!(is_right, "block {block} is not from write {last}");
        }
    }
}

impl Storage for Drive {
    unsafe fn read(
        &self,
        _: BorrowedFd<'_>,
        ranges: &[libc::iovec],
        position: u64,
    ) -> io::Result<usize> {
        let len = self.perform(|medium| {
            let mut position = position as usize;
            for range in ranges {
                let data = &medium.content[position..position + range.iov_len];
                // SAFETY: the caller guarantees that the range is valid for writes.
                unsafe { data.as_ptr().copy_to(range.iov_base.cast(), data.len()) };
                position += data.len();
            }
            ranges.iter().map(|range| range.iov_len).sum()
        });
        self.note_end();
        Ok(len)
    }

    unsafe fn write(
        &self,
        _: BorrowedFd<'_>,
        ranges: &[libc::iovec],
        position: u64,
    ) -> io::Result<usize> {
        let len = self.perform(|medium| {
            let mut data = Vec::new();
            for range in ranges {
                let start = data.len();
                data.resize(start + range.iov_len, 0);
                let from = range.iov_base.cast::<u8>().cast_const();
                // SAFETY: the caller guarantees that the range is valid for reads.
                unsafe { from.copy_to(data[start..].as_mut_ptr(), range.iov_len) };
            }
            medium.write(&data, position as usize);
            data.len()
        });
        self.note_end();
        Ok(len)
    }

    fn flush(&self, _: BorrowedFd<'_>) -> io::Result<()> {
        // Not what is written while this waits.
        let content = {
            let medium = &mut *self.lock();
            medium.is_flushing = true;
            if medium.hold == FlushHold::Wanted {
                medium.hold = FlushHold::Waits;
            }
            medium.content.clone()
        };
        while self.lock().hold == FlushHold::Waits {
            thread::sleep(Duration::from_micros(100));
        }
        self.perform(|medium| medium.durable = content);
        self.lock().is_flushing = false;
        Ok(())
    }

    fn zero(&self, _: BorrowedFd<'_>, _: u64, _: u64, _: bool) -> io::Result<bool> {
        unreachable!("the guest does not use this")
    }

    fn discard(&self, _: BorrowedFd<'_>, _: u64, _: u64) -> io::Result<bool> {
        unreachable!("the guest does not use this")
    }

    /// Not for the guest. The save does this at the end, and the restore at the beginning.
    fn read_content(&self, _: BorrowedFd<'_>, data: &mut [u8], position: u64) -> io::Result<()> {
        let position = position as usize;
        data.copy_from_slice(&self.lock().content[position..position + data.len()]);
        Ok(())
    }
}

/// The port [`FLUSHED`].
struct Flushed(Arc<Drive>);

impl bus::Device for Flushed {
    fn read(&self, _: u64, _: &mut [u8]) -> Option<ConfigChange> {
        unreachable!("the guest only writes")
    }

    /// Checks what a flush has reached (S-J3).
    fn write(&self, _: u64, data: &[u8]) -> Option<ConfigChange> {
        let end = u32::from_le_bytes(data.try_into().unwrap()).into();
        let medium = &mut *self.0.lock();
        medium.flushes += 1;
        let written = u64::saturating_sub(end, BLOCKS).max(1)..end;
        for number in written {
            // It can have been written again since then.
            let position = (number % BLOCKS) as usize * BLOCK;
            let durable = number_at(&medium.durable, position);
            if durable < number {
                let mistake = format!("a flush has reached {durable} and not {number}");
                medium.mistakes.push(mistake);
            }
        }
        None
    }
}

/// What the network knows. Two VMs can continue from one save, each with its own copy.
#[derive(Debug, Clone)]
struct Peer {
    /// The number of the next frame from the guest.
    next: u64,
    /// The last number for the guest, the last one that the guest has got, and what else it has told.
    sent: u64,
    arrived: u64,
    received: u64,
    gaps: u64,
    /// The last number that the guest had in its memory at the last save.
    delivered: u64,
    /// The last number that was sent when the device had found the socket empty for the first time
    /// since it started. It must discard those until then, and none after that (S-N3).
    discarded: Option<u64>,
    /// Whether nothing has arrived yet that was sent after that.
    can_lose: bool,
    /// Frames that were lost, all together and at most in one move.
    lost: u64,
    most_lost: u64,
    mistake: Option<String>,
    random: Random,
}

impl Peer {
    /// A frame from the guest. The pair of sockets loses nothing and keeps the order.
    fn take(&mut self, frame: &[u8]) {
        // After the first mistake, more of them say nothing new.
        if self.mistake.is_none()
            && let Err(mistake) = self.check(frame)
        {
            let mistake = format!("{mistake}, {:x?}", &frame[..frame.len().min(72)]);
            self.mistake = Some(mistake);
        }
    }

    fn check(&mut self, frame: &[u8]) -> Result<(), String> {
        if frame.len() < REST_FROM_GUEST {
            return Err("a short frame".into());
        }
        let number = number_at(frame, NUMBER);
        if number != self.next {
            return Err(format!("frame {number} comes instead of {}", self.next));
        }
        self.next += 1;
        let [arrived, received, gaps] = [8, 16, 24].map(|n| number_at(frame, NUMBER + n));
        if frame.len() != frame_len(number)
            || frame[..HEADER] != [0; HEADER]
            || !is_filled(&frame[REST_FROM_GUEST..], number)
        {
            return Err("a frame with wrong data".into());
        }
        if arrived < self.arrived || arrived > self.sent {
            return Err(format!("the guest has got {arrived}: {self:?}"));
        }
        let lost = (arrived - self.arrived) as i64 - (received as i64 - self.received as i64);
        let gaps = gaps as i64 - self.gaps as i64;
        let first_new = self
            .discarded
            .filter(|last| self.can_lose && arrived > *last);
        let expected = match first_new {
            // Exactly those between what the old VM has got and what the new one gets.
            Some(last) => last - self.delivered,
            // The guest can still tell what the old VM has got.
            None if self.can_lose && arrived > self.delivered => {
                return Err(format!("{arrived} was sent too early: {self:?}"));
            }
            None => 0,
        };
        if (lost, gaps) != (expected as i64, i64::from(expected > 0)) {
            return Err(format!("{lost} were lost, {gaps} times: {self:?}"));
        }
        self.can_lose &= first_new.is_none();
        self.lost += lost as u64;
        self.most_lost = self.most_lost.max(lost as u64);
        self.arrived = arrived;
        self.received = received;
        self.gaps += gaps as u64;
        Ok(())
    }

    /// The next frame for the guest.
    fn frame(&mut self) -> Vec<u8> {
        let number = self.sent + 1;
        let mut frame = vec![0; frame_len(number)];
        frame[HEADER..HEADER + 6].copy_from_slice(&MAC);
        frame[NUMBER..REST_FOR_GUEST].copy_from_slice(&number.to_le_bytes());
        for word in frame[REST_FOR_GUEST..].as_chunks_mut().0 {
            *word = filling(number).to_le_bytes();
        }
        frame
    }
}

struct Link {
    network: Network,
    peer: Peer,
    sent_at: Instant,
    /// Until then, nobody takes the frames of the guest.
    is_busy_until: Instant,
    /// The same without a limit.
    is_held: bool,
}

impl Link {
    /// Returns whether there was a frame.
    fn take(&mut self) -> bool {
        let frame = self.network.receive();
        if let Some(frame) = &frame {
            self.peer.take(frame);
        }
        frame.is_some()
    }

    /// Sends frames when all have arrived. So the guest needs the interrupt of the last one, or
    /// nothing goes on.
    fn work(&mut self) {
        /// The guest can send more all the time.
        const MOST: usize = 64;
        if self.is_held || Instant::now() < self.is_busy_until {
            return;
        }
        let _ = (0..MOST).try_for_each(|_| self.take().then_some(()));
        let peer = &mut self.peer;
        if peer.random.below(1000) == 0 {
            self.is_busy_until = Instant::now() + Duration::from_millis(1);
        }
        // A new VM can lose all of them.
        let are_lost = peer.can_lose && self.sent_at.elapsed() > Duration::from_millis(2);
        if peer.arrived != peer.sent && !are_lost {
            return;
        }
        for _ in 0..=peer.random.below(8) {
            if !self.network.send(&mut peer.frame()) {
                break;
            }
            peer.sent += 1;
        }
        self.sent_at = Instant::now();
    }
}

/// The network, with a thread that works until this is dropped.
struct Wire {
    link: Arc<Mutex<Link>>,
    /// The end for the guest.
    file: Arc<DeviceFile>,
    ends: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Wire {
    fn new(peer: Peer) -> Self {
        let [file, theirs] = pair();
        let now = Instant::now();
        let link = Arc::new(Mutex::new(Link {
            network: Network(HostTap::unchecked(theirs)),
            peer,
            sent_at: now,
            is_busy_until: now,
            is_held: false,
        }));
        let ends = Arc::new(AtomicBool::new(false));
        let (work, stop) = (Arc::clone(&link), Arc::clone(&ends));
        let thread = thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                work.lock().unwrap().work();
                // Others need the lock too.
                thread::sleep(Duration::from_micros(20));
            }
        });
        Self {
            link,
            file,
            ends,
            thread: Some(thread),
        }
    }

    fn peer(&self) -> Peer {
        self.link.lock().unwrap().peer.clone()
    }

    /// Takes all frames of a VM that has been saved. Another VM can continue from here.
    fn peer_after_save(&self, files: &Files) -> Peer {
        let link = &mut *self.link.lock().unwrap();
        link.is_held = false;
        while link.take() {}
        let ram = &files.0[1];
        link.peer.delivered = stress_io::last_delivered(|address| {
            let mut number = [0; 8];
            ram_file::read(ram, address, &mut number);
            u64::from_le_bytes(number)
        });
        link.peer.clone()
    }

    /// Nobody takes the frames of the guest before [`Self::peer_after_save`].
    fn hold(&self) {
        self.link.lock().unwrap().is_held = true;
    }

    /// Nobody takes the frames of the guest for longer than a save needs to stop it.
    fn make_busy(&self) {
        self.link.lock().unwrap().is_busy_until = Instant::now() + Duration::from_millis(20);
    }

    /// The VM will continue, and must not lose this frame. Only a new one discards what it finds.
    fn send_to_stopped(&self) {
        let link = &mut *self.link.lock().unwrap();
        assert!(!link.peer.can_lose);
        if link.network.send(&mut link.peer.frame()) {
            link.peer.sent += 1;
        }
    }

    /// Takes the last frames of a VM that has ended.
    fn take_rest(&self) {
        let link = &mut *self.link.lock().unwrap();
        while link.take() {}
    }

    /// A VM will start.
    fn next_vm(&self) {
        let link = &mut *self.link.lock().unwrap();
        // The frames of the old VM may still be there too.
        let peer = &mut link.peer;
        if peer.random.below(2) == 0 && link.network.send(&mut peer.frame()) {
            peer.sent += 1;
        }
        peer.discarded = None;
        peer.can_lose = true;
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        self.ends.store(true, Ordering::SeqCst);
        let result = self.thread.take().unwrap().join();
        assert!(result.is_ok() || thread::panicking());
    }
}

/// What the device does with its tap.
#[derive(Default)]
struct Use {
    offloads: Mutex<Vec<Offloads>>,
    /// The number of the last frame that it has read and not discarded.
    taken: AtomicU64,
    /// Whether a frame of the guest waits, because the socket is full.
    is_full: AtomicBool,
}

/// Notes what the device does.
struct NotingTap {
    tap: SocketTap,
    link: Arc<Mutex<Link>>,
    noted: Arc<Use>,
}

impl Tap for NotingTap {
    unsafe fn receive(&self, ranges: &[libc::iovec]) -> io::Result<usize> {
        // Nothing can be sent meanwhile.
        let peer = &mut self.link.lock().unwrap().peer;
        // SAFETY: the caller guarantees the same.
        let result = unsafe { self.tap.receive(ranges) };
        match &result {
            Ok(_) if peer.discarded.is_some() => {
                let bytes = ranges.iter().flat_map(|range| {
                    // SAFETY: the kernel has just written there, or the caller had bytes there.
                    unsafe {
                        std::slice::from_raw_parts(range.iov_base.cast::<u8>(), range.iov_len)
                    }
                });
                let start: Vec<u8> = bytes.copied().take(REST_FOR_GUEST).collect();
                if start.len() == REST_FOR_GUEST {
                    let number = number_at(&start, NUMBER);
                    self.noted.taken.store(number, Ordering::SeqCst);
                } else {
                    let mistake = "the device discards a frame after its start";
                    peer.mistake.get_or_insert_with(|| mistake.into());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && peer.discarded.is_none() => {
                peer.discarded = Some(peer.sent);
            }
            _ => {}
        }
        result
    }

    unsafe fn send(&self, ranges: &[libc::iovec]) -> io::Result<usize> {
        // SAFETY: the caller guarantees the same.
        let result = unsafe { self.tap.send(ranges) };
        let is_full = matches!(&result, Err(e) if e.kind() == io::ErrorKind::WouldBlock);
        self.noted.is_full.store(is_full, Ordering::SeqCst);
        result
    }

    fn check(&self) -> Result<(), NicError> {
        self.tap.check()
    }

    fn set_offloads(&self, offloads: Offloads) -> io::Result<()> {
        self.noted.offloads.lock().unwrap().push(offloads);
        self.tap.set_offloads(offloads)
    }

    fn needs_header_len(&self) -> bool {
        self.tap.needs_header_len()
    }
}

/// The files of a save, which are only in memory.
struct Files([File; 2]);

impl Files {
    fn new() -> Self {
        Self([c"state", c"ram"].map(|name| {
            // SAFETY: the name is a valid string.
            let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            // SAFETY: it was just created and has no other owner.
            unsafe { File::from_raw_fd(fd) }
        }))
    }
}

/// A VM with everything outside of it.
struct Running {
    handle: MachineHandle,
    thread: Option<JoinHandle<Result<End, MachineError>>>,
    events: mpsc::Receiver<Event>,
    noted: Arc<Use>,
    board: Board,
    drive: Arc<Drive>,
    wire: Wire,
}

/// If the test fails, the guest must not slow down the others.
impl Drop for Running {
    fn drop(&mut self) {
        self.handle.end();
    }
}

/// How many saves have found the disk in a state that matters.
#[derive(Debug, Default)]
struct Notes {
    /// I/O has ended after the vCPUs were paused.
    saves_with_io: u64,
    /// Requests have gone back to the queue, and the new VM does them.
    saves_with_put_back: u64,
    /// The socket was full, so a frame of the guest waited, and the new VM sends it.
    saves_with_full: u64,
    /// Requests have ended, but the guest does not know it before the new VM tells it.
    saves_with_ended: u64,
}

/// How much was done at some moment.
struct Progress {
    counts: Counts,
    writes: u64,
    sent: u64,
    arrived: u64,
    can_lose: bool,
}

impl Running {
    /// Starts the VM, or continues with the saved state.
    fn new(
        board: Board,
        drive: Arc<Drive>,
        wire: Wire,
        saved: Option<(SavedState, &Files)>,
    ) -> Self {
        let noted: Arc<Use> = Arc::default();
        let tap = Arc::new(NotingTap {
            tap: SocketTap(HostTap::unchecked(Arc::clone(&wire.file))),
            link: Arc::clone(&wire.link),
            noted: Arc::clone(&noted),
        });
        let options = NicOptions { mac: MAC, mtu: MTU };
        let nic = Nic::with_tap(Arc::clone(&wire.file), tap, options, OffloadLimit::new());
        let (nic, disk) = (nic.unwrap(), drive.disk());

        let boot = BootSource::Kernel(Kernel::new(stress_io::image()));
        let topology = Topology::one_package(VCPUS as u32);
        let mut config = Config::new(topology, RAM, boot, Duration::ZERO);
        let mut state = saved.as_ref().map(|(state, _)| Saved::from(state));
        let of_vm = board.clone();
        let flushed = Arc::clone(&drive);
        config.add_devices = Box::new(move |vm, root, editor| {
            of_vm.attach(vm, editor, state.take())?;
            editor.add_ports(FLUSHED, 4, Arc::new(Flushed(Arc::clone(&flushed))))?;
            root.add(DISK_SLOT, VirtioPci::disk(vm, &disk)?)?;
            root.add(NIC_SLOT, VirtioPci::nic(vm, &nic)?)?;
            Ok(())
        });
        let (sender, events) = mpsc::channel();
        let of_events = board.clone();
        config.on_event = Box::new(move |_, event| {
            if let Event::Restored(restored) = &event {
                of_events.restored(&restored.timer_interrupts_added);
            }
            // The others belong to what the test does, or depend on the host.
            if !matches!(
                event,
                Event::Started { .. }
                    | Event::Restored(_)
                    | Event::NewGenerationId(_)
                    | Event::Paused
                    | Event::Resumed
                    | Event::LongStop { .. }
                    | Event::HugePagesMissing(_)
                    | Event::HugePagesUnknown(_)
            ) {
                let _ = sender.send(event);
            }
        });
        let is_restored = saved.is_some();
        let host = Host::open().unwrap();
        let machine = match saved {
            None => Machine::new(host, config),
            Some((state, Files([_, ram]))) => {
                let saved = SavedVm {
                    state,
                    ram,
                    generation_id: OnRestore::Keep,
                    waits: false,
                    time: GuestTime::Saved,
                };
                Machine::restore(host, config, saved, &|| false)
            }
        };
        let mut machine = machine.unwrap_or_else(|e| panic!("{e}"));
        let handle = machine.handle();
        wire.next_vm();
        if is_restored {
            board.clocks_are_still_stopped();
        }
        let thread = thread::spawn(move || {
            let result = machine.run();
            machine.wait_until_unused(TIMEOUT).unwrap();
            result
        });
        let mut running = Self {
            handle,
            thread: Some(thread),
            events,
            noted,
            board,
            drive,
            wire,
        };
        // Until the vCPUs run, it refuses to be saved.
        wait_until("the start", || {
            let thread = running.thread.as_ref().unwrap();
            running.handle.status().has_started || thread.is_finished()
        });
        if running.thread.as_ref().unwrap().is_finished() {
            let result = running.thread.take().unwrap().join();
            panic!("the VM has ended: {result:?}");
        }
        running
    }

    fn progress(&self) -> Progress {
        let peer = self.wire.peer();
        Progress {
            counts: self.board.counts(),
            writes: self.drive.lock().done,
            sent: peer.next,
            arrived: peer.arrived,
            can_lose: peer.can_lose,
        }
    }

    /// What has not gone on since `before`.
    fn standing(&self, before: &Progress) -> Option<String> {
        let now = self.progress();
        // More than a batch, so that at least one was complete. If a restored VM had lost
        // anything of the batch at the save, it would stand.
        let least = 2 * BATCH;
        let standing = [
            ("the disk", now.writes, before.writes + least),
            ("the sent frames", now.sent, before.sent + least),
            ("the received frames", now.arrived, before.arrived + least),
        ];
        let mut standing = standing.into_iter().filter(|(_, now, least)| now < least);
        let first = standing.next().map(|(name, ..)| name.to_string());
        let first = first.or_else(|| now.counts.standing(&before.counts, 1));
        // The next save must not come before the guest has told what the last move has lost.
        first.or_else(|| {
            now.can_lose
                .then(|| "the first frame after the start".into())
        })
    }

    /// Fails if anything is wrong that is known now.
    fn check(&self) {
        let mistake = self.wire.peer().mistake;
        let mistakes = self.drive.lock().mistakes.clone();
        if mistake.is_some() || !mistakes.is_empty() {
            println!("{}", self.describe());
        }
        assert_eq!(mistake, None);
        assert_eq!(mistakes, [""; 0]);
        self.board.counts().check();
        if let Ok(event) = self.events.try_recv() {
            panic!("{event:?}");
        }
    }

    fn wait_for_progress(&self, before: &Progress) {
        let start = Instant::now();
        while let Some(standing) = self.standing(before) {
            self.check();
            // The usual limit is for one step. All of this is many of them, on a busy host.
            if start.elapsed() > 4 * TIMEOUT {
                self.fail(&standing);
            }
            thread::sleep(Duration::from_micros(100));
        }
        self.check();
        // Each VM sets this once, whatever the last user of the tap has left.
        let expected = Offloads {
            checksum: true,
            ..Offloads::default()
        };
        assert_eq!(*self.noted.offloads.lock().unwrap(), [expected]);
    }

    fn describe(&self) -> String {
        let done = self.drive.lock().done;
        let (peer, counts) = (self.wire.peer(), self.board.counts());
        format!("{done} writes\n{peer:?}\n{counts}")
    }

    fn fail(&self, standing: &str) -> ! {
        let progress = || self.describe();
        // The examination can fail, too.
        println!("{standing}: does not go on\n{}", progress());
        let save = || {
            let state = self.try_save(&Files::new()).map_err(|e| e.to_string())?;
            let state = state.0.contents;
            Ok((state.vcpus, format!("{:#?}\n", state.pci)))
        };
        let text = standstill::examine(&self.handle, save, progress);
        panic!("{standing}: does not go on\n{text}");
    }

    /// Saves the VM, and notes what the devices had to do for that.
    fn save_and_note(&self, files: &Files, notes: &mut Notes) -> SavedState {
        let start = Instant::now();
        let (state, pause) = self.save(files);
        let medium = &mut *self.drive.lock();
        medium.slow = SLOW.max(4 * pause).min(Duration::from_millis(500));
        let ended = medium
            .ended
            .iter()
            .filter(|time| **time > start + pause)
            .count();
        notes.saves_with_io += u64::from(ended > 0);
        notes.saves_with_full += u64::from(self.noted.is_full.load(Ordering::SeqCst));
        let functions = &state.contents.pci.functions;
        for function in functions.iter().filter(|f| f.slot == DISK_SLOT.into()) {
            let DeviceState::Virtio(device) = &function.device else {
                panic!("{function:?}");
            };
            let ring = device.rings[0].as_ref().unwrap();
            notes.saves_with_put_back += u64::from(!ring.put_back.is_empty());
            notes.saves_with_ended += u64::from(!ring.ended.is_empty());
        }
        state
    }

    fn save(&self, files: &Files) -> (SavedState, Duration) {
        self.try_save(files).unwrap_or_else(|e| panic!("{e}"))
    }

    /// Returns the time until the vCPUs were paused, too.
    fn try_save(&self, files: &Files) -> Result<(SavedState, Duration), SaveError> {
        let Files([state, ram]) = files;
        self.drive.set_phase(Phase::IsSaved);
        let result = self
            .handle
            .save(&SaveFiles { state, ram }, TIMEOUT, &|| false);
        self.drive.set_phase(Phase::Stands);
        let saved = result?;
        let state = SavedState::read_from_file(state).unwrap();
        Ok((state, saved.times.pause))
    }

    /// Ends the VM. The network remains.
    fn end(mut self) -> (Board, Arc<Drive>, Wire) {
        self.handle.end();
        let thread = self.thread.take().unwrap();
        assert_eq!(wait::join(thread, TIMEOUT).unwrap(), End::Requested);
        self.wire.take_rest();
        self.check();
        self.drive.lock().check();
        // This type has a `Drop`, so its fields cannot be moved out.
        let unused = Wire::new(self.wire.peer());
        let wire = std::mem::replace(&mut self.wire, unused);
        (self.board.clone(), Arc::clone(&self.drive), wire)
    }
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |value| {
        value.parse().unwrap_or_else(|e| panic!("{name}: {e}"))
    })
}

fn seed() -> u64 {
    let time = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos() as u64;
    setting("TIVISOR_STRESS_SEED", time % 1_000_000_007)
}

fn move_often(xapic: bool, moves: u64, is_long: bool, seed: u64) {
    println!("I/O, xAPIC mode: {xapic}, {moves} moves, seed {seed}");
    let start = Instant::now();
    let mut random = Random::new(seed);
    let board = Board::with_more_code(random.next(), xapic);
    let drive = Drive::new(random.next());
    let wire = Wire::new(Peer {
        next: 1,
        sent: 0,
        arrived: 0,
        received: 0,
        gaps: 0,
        delivered: 0,
        discarded: None,
        can_lose: false,
        lost: 0,
        most_lost: 0,
        mistake: None,
        random: Random::new(random.next()),
    });
    let mut vm = Running::new(board, drive, wire, None);
    vm.wait_for_progress(&Progress {
        counts: Counts::new(1),
        writes: 1,
        sent: 1,
        arrived: 0,
        can_lose: true,
    });
    let mut notes = Notes::default();
    // VMs that went on after their save.
    let mut both = 0;
    let files = Files::new();
    let mut number = 0;
    // On a busy host, or on one with few CPUs, some of this comes less often. The short test then
    // goes on, up to a limit.
    while number < moves
        || !is_long && number < 10 * moves && !is_enough(&vm.board.counts(), &notes, both, 1)
    {
        number += 1;
        thread::sleep(Duration::from_nanos(random.below(300_000)));
        if random.below(2) == 0 {
            // Other flushes wait for this one, and go back to the queue if the device stops now.
            // With few CPUs, it has often ended before that. So if this is rare, it waits for the save.
            if 10 * notes.saves_with_put_back < number {
                vm.drive.lock().hold = FlushHold::Wanted;
                let wait = Instant::now();
                while vm.drive.lock().hold != FlushHold::Waits {
                    if wait.elapsed() > TIMEOUT {
                        vm.fail("the guest, which has to flush,");
                    }
                    thread::yield_now();
                }
            } else {
                let limit = Instant::now() + Duration::from_millis(5);
                while !vm.drive.lock().is_flushing && Instant::now() < limit {
                    thread::yield_now();
                }
            }
        }
        if random.below(4) == 0 {
            // Frames of the guest wait for the network. With few CPUs, the guest can need long until the
            // socket is full, and the save until the guest stands. So if this is rare, nobody takes
            // the frames in all that time. The guest sends more on its own, so this always ends.
            let is_rare = 10 * notes.saves_with_full < number;
            if is_rare {
                vm.wire.hold();
            }
            let wait = Instant::now();
            while !vm.noted.is_full.load(Ordering::SeqCst)
                && (is_rare || wait.elapsed() < Duration::from_millis(5))
            {
                if wait.elapsed() > TIMEOUT {
                    vm.fail("the guest, which has to fill the socket,");
                }
                vm.wire.make_busy();
                thread::yield_now();
            }
        }
        let state = vm.save_and_note(&files, &mut notes);
        let before = vm.progress();
        let copy = vm.drive.copy();
        let peer = vm.wire.peer_after_save(&files);
        // Everything that the device has read is in the memory of the guest. Its buffers are so large
        // that the VMM needs none of its own.
        assert_eq!(peer.delivered, vm.noted.taken.load(Ordering::SeqCst));
        vm = if random.below(3) == 0 {
            // The old VM goes on with its own disk, and the new one with the copy.
            both += 1;
            let board = vm.board.copy();
            let before_old = vm.progress();
            vm.drive.set_phase(Phase::Runs);
            vm.wire.send_to_stopped();
            vm.handle.resume(TIMEOUT).unwrap();
            vm.wait_for_progress(&before_old);
            vm.end();
            Running::new(board, copy, Wire::new(peer), Some((state, &files)))
        } else {
            let (board, old, wire) = vm.end();
            assert_eq!(old.lock().phase, Phase::Stands);
            Running::new(board, copy, wire, Some((state, &files)))
        };
        vm.wait_for_progress(&before);
        if number % 100 == 0 {
            println!("{number} after {:?}", start.elapsed());
        }
    }
    vm.board.set_quiet(true);
    wait_until("the last interrupts", || vm.board.counts().is_idle());
    let (board, drive, wire) = vm.end();
    let (counts, peer, medium) = (board.counts(), wire.peer(), drive.lock().clone());
    println!(
        "I/O, xAPIC mode: {xapic}, seed {seed}: {number} moves in {:?}\n{counts}\n\
         {} writes, {} times flushed, {} frames sent, {} received, {} lost in the moves, {} in one at most\n\
         moved BARs and stops of the bus master: {:?}, {notes:?}, \
         {both} VMs went on",
        start.elapsed(),
        medium.done - 1,
        medium.flushes,
        peer.next - 1,
        peer.received,
        peer.lost,
        peer.most_lost,
        counts.changes,
    );
    // Without this, the test could succeed without testing anything.
    let least = if is_long { moves } else { 1 };
    assert!(is_enough(&counts, &notes, both, least), "{both} {notes:?}");
}

/// Whether everything has happened that a test of so many moves should see.
fn is_enough(counts: &Counts, notes: &Notes, both: u64, moves: u64) -> bool {
    let changes = counts.changes.as_flattened();
    both > 0
        && 4 * notes.saves_with_io >= moves
        && 20 * notes.saves_with_put_back >= moves
        && 20 * notes.saves_with_full >= moves
        && changes.iter().all(|&count| 10 * count >= moves)
}

#[test]
fn io_goes_on_after_each_move() {
    let seed = seed();
    for xapic in [false, true] {
        move_often(xapic, 20, false, seed);
    }
}

#[test]
#[ignore = "takes minutes"]
fn io_goes_on_after_each_move_long() {
    let seed = seed();
    let moves = setting("TIVISOR_STRESS_MOVES", 1000);
    for xapic in [false, true] {
        move_often(xapic, moves, true, seed);
    }
}
