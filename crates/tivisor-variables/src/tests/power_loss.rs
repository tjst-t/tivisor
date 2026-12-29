//! The host loses power while a VM changes its variables on a real file system (12.1).
//!
//! The test itself is the disk: it answers the requests of the driver `nbd`, and keeps all of them in
//! their order. From these it makes the disk as it can be after a loss of power at any moment. What was
//! written before the last completed flush is there. Of everything after that, each sector can be there
//! or not, in any order. Then the file system is mounted again, and the VM starts.
//!
//! It needs root and the module `nbd`, so it only runs in the VM of `scripts/test-on-kernel.sh`:
//!
//! ```text
//! TEST_AS_ROOT=1 TEST_NAME=tests::power_loss::stored_variables_survive_a_loss_of_power \
//!     scripts/test-on-kernel.sh 6.12
//! ```
//!
//! It does not show what a real disk does that ignores a flush, or that damages other data.

use std::cell::Cell;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::files::TestDirectory;
use super::vm::{Host, LARGE, Record, Truth, Use, run, value_of};
use super::*;
use crate::directory::{Files, LoadError};

const SECTOR: usize = 512;
const BLOCK: usize = 4096;

/// The content of a disk. Copies share what is the same.
#[derive(Clone)]
struct Image(Vec<Arc<[u8; BLOCK]>>);

impl Image {
    fn read_file(path: &Path) -> Self {
        let file = File::open(path).unwrap();
        let zero = Arc::new([0; BLOCK]);
        let count = file.metadata().unwrap().len() / BLOCK as u64;
        let block = |i| {
            let mut data = [0; BLOCK];
            file.read_exact_at(&mut data, i * BLOCK as u64).unwrap();
            match data == [0; BLOCK] {
                true => zero.clone(),
                false => Arc::new(data),
            }
        };
        Self((0..count).map(block).collect())
    }

    fn len(&self) -> usize {
        self.0.len() * BLOCK
    }

    fn read(&self, mut at: usize, mut data: &mut [u8]) {
        while !data.is_empty() {
            let start = at % BLOCK;
            let len = data.len().min(BLOCK - start);
            let (now, rest) = data.split_at_mut(len);
            now.copy_from_slice(&self.0[at / BLOCK][start..start + len]);
            (at, data) = (at + len, rest);
        }
    }

    fn write(&mut self, mut at: usize, mut data: &[u8]) {
        while !data.is_empty() {
            let start = at % BLOCK;
            let (now, rest) = data.split_at(data.len().min(BLOCK - start));
            let block = Arc::make_mut(&mut self.0[at / BLOCK]);
            block[start..start + now.len()].copy_from_slice(now);
            (at, data) = (at + now.len(), rest);
        }
    }
}

/// What has happened, in this order. Each request was answered before the next one was read.
#[derive(Clone)]
enum Event {
    /// The position and the data. The flag says that it was on the disk before the answer.
    Write(usize, Arc<[u8]>, bool),
    Flush,
    State(State),
}

/// What has to be there from now on.
#[derive(Clone)]
enum State {
    Vm(Vm),
    /// The directory of a new store. It has no files yet.
    Directory,
}

/// What the next start gets and may find, and whether the guest runs now.
#[derive(Clone)]
struct Vm {
    record: Record,
    truth: Truth,
    guest_runs: bool,
}

/// What the driver uses as a disk.
struct Disk {
    image: Image,
    events: Vec<Event>,
}

/// The interface of the driver (`linux/nbd.h`), and the protocol of NBD.
mod nbd {
    pub(super) const SET_SOCK: libc::Ioctl = 0xab00;
    pub(super) const SET_BLKSIZE: libc::Ioctl = 0xab01;
    pub(super) const DO_IT: libc::Ioctl = 0xab03;
    pub(super) const CLEAR_SOCK: libc::Ioctl = 0xab04;
    pub(super) const SET_SIZE_BLOCKS: libc::Ioctl = 0xab07;
    pub(super) const DISCONNECT: libc::Ioctl = 0xab08;
    pub(super) const SET_FLAGS: libc::Ioctl = 0xab0a;

    /// Flags are used, and there are FLUSH and FUA.
    pub(super) const FLAGS: libc::c_ulong = 1 | 1 << 2 | 1 << 3;

    pub(super) const REQUEST: u32 = 0x2560_9513;
    pub(super) const REPLY: u32 = 0x6744_6698;
    pub(super) const READ: u32 = 0;
    pub(super) const WRITE: u32 = 1;
    pub(super) const END: u32 = 2;
    pub(super) const FLUSH: u32 = 3;
    pub(super) const FUA: u32 = 1 << 16;
}

fn answer(mut socket: UnixStream, disk: &Mutex<Disk>) {
    loop {
        let mut request = [0; 28];
        if socket.read_exact(&mut request).is_err() {
            return;
        }
        let number = |at: usize| u32::from_be_bytes(request[at..at + 4].try_into().unwrap());
        assert_eq!(number(0), nbd::REQUEST);
        let at = usize::try_from(u64::from(number(16)) << 32 | u64::from(number(20))).unwrap();
        let mut data = vec![0; number(24) as usize];
        let mut reply = Vec::new();
        reply.extend(nbd::REPLY.to_be_bytes());
        reply.extend([0; 4]);
        reply.extend(&request[8..16]);
        let kind = number(4);
        match kind & !nbd::FUA {
            nbd::READ => {
                disk.lock().unwrap().image.read(at, &mut data);
                reply.extend(data);
            }
            nbd::WRITE => {
                socket.read_exact(&mut data).unwrap();
                let mut disk = disk.lock().unwrap();
                disk.image.write(at, &data);
                let is_safe = kind & nbd::FUA != 0;
                disk.events.push(Event::Write(at, data.into(), is_safe));
            }
            nbd::FLUSH => disk.lock().unwrap().events.push(Event::Flush),
            nbd::END => return,
            _ => panic!("unknown request {kind:#x}"),
        }
        socket.write_all(&reply).unwrap();
    }
}

/// Where a file system can be mounted.
#[derive(Debug, Clone)]
struct Place {
    /// Of the device.
    number: usize,
    path: PathBuf,
}

/// A mounted file system on a disk of this process.
struct Mounted {
    disk: Arc<Mutex<Disk>>,
    device: File,
    threads: Vec<JoinHandle<()>>,
    path: PathBuf,
}

fn control(device: &File, operation: libc::Ioctl, value: libc::c_ulong) -> io::Result<()> {
    // SAFETY: these operations only use the number.
    match unsafe { libc::ioctl(device.as_raw_fd(), operation, value) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

fn to_c(text: &Path) -> CString {
    CString::new(text.to_str().unwrap()).unwrap()
}

impl Mounted {
    fn new(image: Image, place: &Place) -> io::Result<Self> {
        let Place { number, path } = place;
        let node = PathBuf::from(format!("/dev/nbd{number}"));
        let state = PathBuf::from(format!("/sys/block/nbd{number}"));
        let device = File::options().read(true).write(true).open(&node)?;
        let (ours, theirs) = UnixStream::pair()?;
        control(&device, nbd::SET_BLKSIZE, SECTOR as _)?;
        let sectors = image.len() / SECTOR;
        control(&device, nbd::SET_SIZE_BLOCKS, sectors as _)?;
        control(&device, nbd::SET_FLAGS, nbd::FLAGS)?;
        control(&device, nbd::SET_SOCK, theirs.as_raw_fd() as _)?;
        let disk = Arc::new(Mutex::new(Disk {
            image,
            events: Vec::new(),
        }));
        let of_thread = disk.clone();
        let server = thread::spawn(move || answer(ours, &of_thread));
        let of_thread = device.try_clone()?;
        let driver = thread::spawn(move || {
            // It returns at the end, with an error or not.
            let _ = control(&of_thread, nbd::DO_IT, 0);
            drop(theirs);
        });
        let mounted = Self {
            disk,
            device,
            threads: vec![server, driver],
            path: path.clone(),
        };
        // The size is only known after the thread of the driver has started.
        let deadline = Instant::now() + Duration::from_secs(60);
        let has_size = || {
            let size = fs::read_to_string(state.join("size")).unwrap();
            size.trim() == sectors.to_string() && state.join("pid").exists()
        };
        while !has_size() {
            assert!(Instant::now() < deadline, "the driver does not start");
            thread::sleep(Duration::from_millis(1));
        }
        let [source, target] = [&node, path].map(|path| to_c(path));
        // SAFETY: all texts end with a zero, and there are no options.
        let result = unsafe {
            libc::mount(
                source.as_ptr(),
                target.as_ptr(),
                c"ext4".as_ptr(),
                0,
                std::ptr::null(),
            )
        };
        match result {
            0 => Ok(mounted),
            _ => {
                let e = io::Error::last_os_error();
                mounted.disconnect();
                Err(e)
            }
        }
    }

    fn unmount(self) -> Vec<Event> {
        let path = to_c(&self.path);
        // SAFETY: the text ends with a zero.
        let result = unsafe { libc::umount(path.as_ptr()) };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
        self.disconnect()
    }

    fn disconnect(self) -> Vec<Event> {
        control(&self.device, nbd::DISCONNECT, 0).unwrap();
        for thread in self.threads {
            thread.join().unwrap();
        }
        control(&self.device, nbd::CLEAR_SOCK, 0).unwrap();
        drop(self.device);
        std::mem::take(&mut self.disk.lock().unwrap().events)
    }
}

/// What was written to the directory last.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Change {
    /// A new file got its name.
    New(Kind),
    /// A prepared generation became valid.
    Activated,
    Removed,
}

/// One call that waits for the disk, and is left out to show that the test finds it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Mistake {
    None,
    /// The content of a file.
    NoSync,
    /// The names after this change.
    NoSyncOfNames(Change),
}

/// The real files. What the VMM does comes between the requests of the disk.
struct Watched {
    directory: Directory,
    disk: Arc<Mutex<Disk>>,
    mistake: Mistake,
    last: Cell<Option<Change>>,
}

impl Files for Watched {
    type File = File;

    fn names(&self, max: usize) -> io::Result<Vec<Vec<u8>>> {
        self.directory.names(max)
    }
    fn load(&self, name: Name) -> Result<Vec<u8>, LoadError> {
        self.directory.load(name)
    }
    fn create(&self) -> io::Result<File> {
        self.directory.create()
    }
    fn write(&self, file: &File, data: &[u8]) -> io::Result<()> {
        self.directory.write(file, data)
    }
    fn sync(&self, file: &File) -> io::Result<()> {
        match self.mistake {
            Mistake::NoSync => Ok(()),
            _ => self.directory.sync(file),
        }
    }
    fn rename(&self, from: Name, to: Name) -> io::Result<()> {
        self.last.set(Some(match (from, to) {
            (Name::Writing, Name::Generation(_, kind)) => Change::New(kind),
            _ => Change::Activated,
        }));
        self.directory.rename(from, to)
    }
    fn remove(&self, name: Name) -> io::Result<()> {
        self.last.set(Some(Change::Removed));
        self.directory.remove(name)
    }
    fn sync_names(&self) -> io::Result<()> {
        match (self.mistake, self.last.get()) {
            (Mistake::NoSyncOfNames(change), Some(last)) if change == last => Ok(()),
            _ => self.directory.sync_names(),
        }
    }
}

impl Host for Rc<Watched> {
    fn write_record(&self, _: &Record) -> io::Result<()> {
        Ok(())
    }

    fn changed(&self, record: &Record, truth: &Truth, guest_runs: bool) {
        let event = Event::State(State::Vm(Vm {
            record: record.clone(),
            truth: truth.clone(),
            guest_runs,
        }));
        self.disk.lock().unwrap().events.push(event);
    }
}

/// A new file system.
fn create_file_system(directory: &TestDirectory) -> Image {
    let path = directory.0.join("image");
    File::create(&path).unwrap().set_len(64 << 20).unwrap();
    let mut command = Command::new("mke2fs");
    let arguments = ["-q", "-F", "-t", "ext4", "-b", "4096", "-J", "size=4"];
    let status = command.args(arguments).arg(&path).status().unwrap();
    assert!(status.success(), "{status}");
    let image = Image::read_file(&path);
    fs::remove_file(path).unwrap();
    image
}

/// Numbers that look random, but are the same each time.
struct Random(u64);

impl Random {
    fn below(&mut self, end: usize) -> usize {
        // The constants of SplitMix64.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ z >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ z >> 31) % end as u64) as usize
    }
}

/// What is left of the writes that no flush has confirmed.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Rest {
    Nothing,
    Everything,
    /// All of them, but the last one first.
    Reversed,
    /// Some of the requests, in any order.
    Requests,
    /// Some of the sectors, in any order.
    Sectors,
    /// Everything except one request.
    AllButOne,
}

/// How often each of them is tried.
const RESTS: [(Rest, usize); 6] = [
    (Rest::Nothing, 1),
    (Rest::Everything, 1),
    (Rest::Reversed, 1),
    (Rest::Requests, 6),
    (Rest::Sectors, 10),
    (Rest::AllButOne, 2),
];

/// Writes that are not safe yet: the position and the data.
type Writes = Vec<(usize, Arc<[u8]>)>;

/// The same writes, one sector each. Only sectors with these positions stay. The superblock of the file
/// system stays in one part, because this test is about the files.
fn to_sectors(writes: &Writes, stays: impl Fn(usize) -> bool) -> Writes {
    const SUPERBLOCK: usize = 1024;
    let mut sectors = Writes::new();
    for (start, data) in writes {
        let mut done = 0;
        while done < data.len() {
            let at = start + done;
            let len = if at == SUPERBLOCK { 1024 } else { SECTOR };
            let len = len.min(data.len() - done);
            if stays(at) {
                sectors.push((at, data[done..done + len].into()));
            }
            done += len;
        }
    }
    sectors
}

fn after_power_loss(
    safe: &Image,
    unsafe_writes: &Writes,
    rest: Rest,
    random: &mut Random,
) -> Image {
    let mut writes = unsafe_writes.clone();
    match rest {
        Rest::Nothing => writes.clear(),
        Rest::Everything => {}
        Rest::Reversed => writes.reverse(),
        Rest::AllButOne => {
            if !writes.is_empty() {
                writes.remove(random.below(writes.len()));
            }
        }
        Rest::Requests | Rest::Sectors => {
            if rest == Rest::Sectors {
                writes = to_sectors(&writes, |_| true);
            }
            // Few or many of them.
            let part = 1 + random.below(9);
            writes.retain(|_| random.below(10) < part);
            for i in (1..writes.len()).rev() {
                writes.swap(i, random.below(i + 1));
            }
        }
    }
    let mut image = safe.clone();
    for (at, data) in writes {
        image.write(at, &data);
    }
    image
}

/// Starts the VM from this disk. The error says what is wrong.
fn check(image: Image, state: &State, place: &Place) -> Result<(), String> {
    let path = &place.path;
    let mounted = Mounted::new(image, place).map_err(|e| format!("mount: {e}"))?;
    let test = || {
        let directory =
            Directory::open(&path.join("store")).map_err(|e| format!("directory: {e}"))?;
        let State::Vm(vm) = state else {
            return Ok(());
        };
        let Vm {
            record,
            truth,
            guest_runs,
        } = vm;
        let names = directory.names(100).unwrap();
        if *guest_runs && names.iter().any(|name| name.ends_with(b".prepared")) {
            return Err("a prepared generation has come back".into());
        }
        let locked = Locked::lock(directory, Instant::now()).unwrap();
        let opened = locked.open(record.recorded.clone());
        let opened = opened.map_err(|e| format!("open: {e}"))?;
        let candidate = opened.candidate().ok_or("no candidate")?;
        if !record.accepts(&candidate.generation) {
            return Err(format!("{record:?} does not accept {candidate:?}"));
        }
        let found = value_of(&candidate.content);
        if !truth.allows(found) {
            return Err(format!("{found} instead of {truth:?}"));
        }
        // It also starts, which writes to the same disk.
        let host = Rc::new(Watched {
            directory: Directory::open(&path.join("store")).unwrap(),
            disk: mounted.disk.clone(),
            mistake: Mistake::None,
            last: Cell::new(None),
        });
        drop(opened);
        let (mut record, mut truth) = (record.clone(), Truth::of(found));
        run(&host, &mut record, &mut truth, Use::Start, &[found])
    };
    let result = test();
    mounted.unmount();
    result
}

/// Uses a store on this disk, and returns all that the disk has seen.
fn record_events(image: Image, place: &Place, mistake: Mistake) -> Vec<Event> {
    let path = &place.path;
    let mounted = Mounted::new(image, place).unwrap();
    let store = path.join("store");
    fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    let host = Rc::new(Watched {
        directory: Directory::open_new(&store).unwrap(),
        disk: mounted.disk.clone(),
        mistake,
        last: Cell::new(None),
    });
    let (old, _) = file(number(1, 7), 7);
    let mut record = Record::stopped(&old);
    let mut truth = Truth::of(7);
    // Values from `LARGE` on have as much as a store can have.
    for (how, changes) in [
        (Use::NewStore(1), &[2, 3, 4][..]),
        (Use::Start, &[5, 6]),
        (Use::Restore(7), &[8, 9]),
        (Use::Change(10), &[]),
        (Use::Start, &[LARGE, LARGE + 1, 11]),
        (Use::Restore(LARGE + 2), &[LARGE + 3]),
        // The record names a prepared generation that is not used.
        (Use::Change(12), &[]),
        (Use::Restore(13), &[14]),
    ] {
        run(&host, &mut record, &mut truth, how, changes).unwrap();
    }
    drop(host);
    mounted.unmount()
}

/// How a new directory gets its name on the disk.
#[derive(Debug, Clone, Copy, PartialEq)]
enum NameOfDirectory {
    /// Nobody cares.
    NoSync,
    Usual,
    /// The user may not read the parent.
    UnreadableParent,
    /// The directory is only used where it is mounted a second time.
    MountedAgain,
    /// The same, but only the directory with the name `..` is written.
    MountedAgainNoSync,
}

/// Creates a store, but no files in it. `other` is a directory that is not on this disk.
fn record_directory(image: Image, place: &Place, how: NameOfDirectory, other: &Path) -> Vec<Event> {
    use NameOfDirectory::*;
    let path = &place.path;
    let mounted = Mounted::new(image, place).unwrap();
    // The disk has other work too.
    fs::write(path.join("other"), vec![7; 100_000]).unwrap();
    let store = path.join("store");
    fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    let is_mounted = matches!(how, MountedAgain | MountedAgainNoSync);
    let [source, target] = [&store, other].map(to_c);
    if is_mounted {
        // SAFETY: all texts end with a zero, and there are no options.
        let result = unsafe {
            libc::mount(
                source.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND,
                std::ptr::null(),
            )
        };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
    }
    match how {
        NoSync => {}
        Usual => drop(Directory::open_new(&store).unwrap()),
        UnreadableParent => {
            let error = io::Error::from_raw_os_error(libc::EACCES);
            let directory = Directory::open(&store).unwrap();
            directory.sync_name(Err(error)).unwrap();
        }
        MountedAgain => drop(Directory::open_new(other).unwrap()),
        MountedAgainNoSync => File::open(other.join("..")).unwrap().sync_all().unwrap(),
    }
    let event = Event::State(State::Directory);
    mounted.disk.lock().unwrap().events.push(event);
    if is_mounted {
        // SAFETY: the text ends with a zero.
        let result = unsafe { libc::umount(target.as_ptr()) };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
    }
    mounted.unmount()
}

/// A disk after a loss of power.
struct Case {
    image: Image,
    state: State,
    text: String,
}

/// The disks after a loss of power at each moment.
fn cases(base: &Image, events: &[Event]) -> Vec<Case> {
    let mut safe = base.clone();
    let mut writes = Writes::new();
    let mut state = None;
    let mut random = Random(1);
    let mut cases = Vec::new();
    for (position, event) in events.iter().enumerate() {
        match event {
            Event::Write(at, data, false) => writes.push((*at, data.clone())),
            Event::Write(at, data, true) => {
                // An older write of the same place cannot replace this any more.
                let range = *at..*at + data.len();
                writes = to_sectors(&writes, |at| !range.contains(&at));
                safe.write(*at, data);
            }
            Event::Flush => {
                for (at, data) in writes.drain(..) {
                    safe.write(at, &data);
                }
            }
            Event::State(new) => state = Some(new),
        }
        // At first, nothing has to be there.
        let Some(state) = state else {
            continue;
        };
        for (rest, count) in RESTS {
            let count = if writes.is_empty() { 0 } else { count };
            for _ in 0..count.max(usize::from(rest == Rest::Nothing)) {
                let places: Vec<_> = writes.iter().map(|(at, data)| (*at, data.len())).collect();
                cases.push(Case {
                    image: after_power_loss(&safe, &writes, rest, &mut random),
                    state: state.clone(),
                    text: format!("after event {position} ({rest:?} of {places:?})"),
                });
            }
        }
    }
    cases
}

/// Everything that is wrong after a loss of power at each moment.
fn find_errors(cases: Vec<Case>, places: &[Place]) -> Vec<String> {
    let cases = Mutex::new(cases.into_iter());
    let errors = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for place in places {
            scope.spawn(|| {
                let next = || cases.lock().unwrap().next();
                while let Some(Case { image, state, text }) = next() {
                    if let Err(e) = check(image, &state, place) {
                        errors.lock().unwrap().push(format!("{text}: {e}"));
                    }
                }
            });
        }
    });
    errors.into_inner().unwrap()
}

/// Prints how many disks after a loss of power there are, and in how many of them something is wrong.
fn count(
    what: &dyn std::fmt::Debug,
    base: &Image,
    events: &[Event],
    places: &[Place],
) -> (usize, usize) {
    let requests = events.iter().filter(|e| !matches!(e, Event::State(..)));
    let requests = requests.count();
    let cases = cases(base, events);
    let count = cases.len();
    let errors = find_errors(cases, places);
    println!(
        "{what:?}: {requests} requests to the disk, {count} losses of power, {} errors, the first \
         one: {:?}",
        errors.len(),
        errors.first()
    );
    (count, errors.len())
}

#[test]
fn stored_variables_survive_a_loss_of_power() {
    // SAFETY: this has no arguments and always works.
    let is_root = unsafe { libc::geteuid() } == 0;
    if !is_root || std::env::var_os("TIVISOR_TEST_VM").is_none() {
        println!("NOT TESTED: this needs root in the VM of scripts/test-on-kernel.sh");
        return;
    }
    let directory = TestDirectory::new();
    let places: Vec<_> = (0..8)
        .map(|number| {
            let path = directory.0.join(format!("mounted-{number}"));
            fs::create_dir(&path).unwrap();
            Place { number, path }
        })
        .collect();
    let base = create_file_system(&directory);
    for mistake in [
        Mistake::NoSync,
        Mistake::NoSyncOfNames(Change::New(Kind::Prepared)),
        Mistake::NoSyncOfNames(Change::New(Kind::Valid)),
        Mistake::NoSyncOfNames(Change::Activated),
        Mistake::NoSyncOfNames(Change::Removed),
        Mistake::None,
    ] {
        let events = record_events(base.clone(), &places[0], mistake);
        let (all, errors) = count(&mistake, &base, &events, &places);
        // Every mistake has to be noticed.
        assert_eq!(errors == 0, mistake == Mistake::None);
        assert!(all > 1_000 || mistake != Mistake::None, "{all}");
    }

    // The files are not enough: ext4 writes the name of the directory together with their names, but
    // other file systems need not do that. So this looks at the time before there are any.
    use NameOfDirectory::*;
    let other = directory.0.join("mounted-again");
    fs::create_dir(&other).unwrap();
    for how in [
        NoSync,
        MountedAgainNoSync,
        Usual,
        UnreadableParent,
        MountedAgain,
    ] {
        let events = record_directory(base.clone(), &places[0], how, &other);
        let (_, errors) = count(&how, &base, &events, &places);
        assert_eq!(errors != 0, matches!(how, NoSync | MountedAgainNoSync));
    }
}
