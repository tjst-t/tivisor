//! Real files as disks. Real taps are in `virtio/tests/net/host_tap.rs`.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;

use super::*;
use crate::lists;

const SIZE: u64 = 1 << 20;

/// Opens a new file without a name, as somebody does who knows nothing of TiVisor.
pub(crate) fn new_file() -> OwnedFd {
    let program = std::env::current_exe().unwrap();
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    options.custom_flags(libc::O_TMPFILE);
    let file = options.open(program.parent().unwrap()).unwrap();
    file.set_len(SIZE).unwrap();
    file.into()
}

/// Opens the same file again.
pub(crate) fn open_again(file: impl AsFd, read_only: bool) -> OwnedFd {
    let path = format!("/proc/self/fd/{}", file.as_fd().as_raw_fd());
    let mut options = OpenOptions::new();
    options.read(true).write(!read_only);
    options.open(path).unwrap().into()
}

pub(crate) fn disk(file: OwnedFd, read_only: bool) -> NewDevice {
    let options = DiskOptions {
        read_only,
        ..DiskOptions::default()
    };
    NewDevice::Disk { file, options }
}

/// Whether others can lock the file for writing. The answer does not depend on who has it open.
pub(crate) fn is_locked(file: impl AsFd) -> bool {
    let file = open_again(file, false);
    if Disk::lock(file.as_fd(), false).is_err() {
        return true;
    }
    // A program that another test starts now has the file for a moment, and with it the lock.
    // SAFETY: all bytes of this structure can be zero. That is the whole file.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_UNLCK as libc::c_short;
    // SAFETY: the kernel only reads the structure.
    let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &raw const lock) };
    assert_eq!(result, 0);
    false
}

/// For a file that nobody in this process has locked any more. Other tests start programs, and each of
/// them has the files of this process for a moment.
#[track_caller]
pub(crate) fn wait_until_unlocked(file: impl AsFd) {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while is_locked(file.as_fd()) {
        assert!(std::time::Instant::now() < end, "the file is still locked");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

pub(crate) fn is_direct(file: impl AsFd) -> bool {
    received::flags(file.as_fd()).unwrap() & libc::O_DIRECT != 0
}

fn check(device: NewDevice, files: &DeviceFiles) -> Result<ReadyDevice, NotReady> {
    device.check(files, || false)
}

#[test]
fn the_lists_are_known() {
    let file = File::open("/dev/null").unwrap();
    let number = file.as_raw_fd();
    let list = allowed(NewFile::Disk(number));
    lists::check("hotplug-check", &list, &[(number, "DISK")]);
    let nic = allowed(NewFile::Tap(number));
    lists::check("hotplug-check for a tap", &nic, &[(number, "TAP")]);
    // The kernel ends the process if the thread needs more than the one that creates it.
    let mut all = Allowed::common();
    add_checks_of_disks(&mut all);
    assert_eq!(all.missing(&list), [""; 0]);
    let mut all = Allowed::common();
    add_checks_of_nics(&mut all);
    assert_eq!(all.missing(&nic), [""; 0]);
}

#[test]
fn a_disk_is_locked_and_registered_until_it_is_closed() {
    for read_only in [false, true] {
        let files = DeviceFiles::default();
        let file = new_file();
        let device = disk(open_again(&file, read_only), read_only);
        let ready = check(device, &files).unwrap();
        assert!(is_locked(&file));
        assert_eq!(files.len(), 1);
        drop(ready);
        wait_until_unlocked(&file);
        assert_eq!(files.len(), 0);
    }
}

/// The duplicate has the same flags and the same lock. So it must not change before it is refused.
#[test]
fn a_disk_of_another_device_is_not_changed() {
    let files = DeviceFiles::default();
    let used = DeviceFile::from(new_file());
    let identity = Disk::identify(used.as_fd(), false).unwrap();
    files.add_disk(&used, identity, false, 8).unwrap();
    for file in [used.try_clone().unwrap(), open_again(&used, false)] {
        let copy = file.try_clone().unwrap();
        let error = check(disk(file, false), &files).unwrap_err();
        let NotReady::Registration(NotRegistered::SameDisk) = &error else {
            panic!("{error}");
        };
        assert!(!is_direct(&copy));
        wait_until_unlocked(&copy);
        assert_eq!(files.len(), 1);
    }
    // The guest can write with neither of them.
    let files = DeviceFiles::default();
    let all = [(); 2].map(|()| {
        let file = open_again(&used, true);
        check(disk(file, true), &files).unwrap()
    });
    assert_eq!(files.len(), 2);
    drop(all);
}

#[test]
fn a_disk_that_cannot_be_used_leaves_nothing() {
    let files = DeviceFiles::default();
    let file = new_file();
    // Another process would have an open file of its own too.
    let other = open_again(&file, false);
    Disk::lock(other.as_fd(), false).unwrap();
    for read_only in [false, true] {
        let device = disk(open_again(&file, read_only), read_only);
        let error = check(device, &files).unwrap_err();
        let NotReady::Disk(DiskError::InUse { .. }) = &error else {
            panic!("{error}");
        };
        assert_eq!(files.len(), 0);
    }
    drop(other);

    let empty = new_file();
    File::from(empty.try_clone().unwrap()).set_len(0).unwrap();
    let error = check(disk(empty.try_clone().unwrap(), false), &files).unwrap_err();
    assert!(matches!(error, NotReady::Disk(DiskError::Size { .. })));
    // The duplicate keeps the lock, as the document says.
    assert!(is_locked(&empty));
    assert_eq!(files.len(), 0);

    for (file, read_only) in [
        (File::open("/dev/null").unwrap().into(), true),
        // Only for reading.
        (open_again(&file, true), false),
        // And for writing too.
        (open_again(&file, false), true),
    ] {
        let copy = file.try_clone().unwrap();
        let flags = received::flags(copy.as_fd()).unwrap();
        let error = check(disk(file, read_only), &files).unwrap_err();
        let NotReady::Disk(DiskError::NotADisk | DiskError::Access { .. }) = &error else {
            panic!("{error}");
        };
        assert_eq!(received::flags(copy.as_fd()).unwrap(), flags);
        assert_eq!(files.len(), 0);
    }
    wait_until_unlocked(&file);
}

#[test]
fn a_canceled_check_does_not_change_the_file() {
    let files = DeviceFiles::default();
    let file = new_file();
    let copy = file.try_clone().unwrap();
    let registered = || {
        assert_eq!(files.len(), 1);
        true
    };
    let result = disk(file, false).check(&files, registered);
    assert!(matches!(result, Err(NotReady::Canceled)));
    assert!(!is_direct(&copy));
    wait_until_unlocked(&copy);
    assert_eq!(files.len(), 0);
}

/// The thread may not set the flags of such a file, and would end the process.
#[test]
fn a_file_that_sends_signals_is_refused() {
    let (socket, _other) = std::os::unix::net::UnixStream::pair().unwrap();
    check_signals(socket.as_fd()).unwrap();
    let flags = received::flags(socket.as_fd()).unwrap();
    received::add_flag(socket.as_fd(), flags, SIGNALS).unwrap();
    let error = check_signals(socket.as_fd()).unwrap_err();
    assert!(matches!(error, NotReady::SendsSignals), "{error}");
    // Closed is not the same as without signals.
    let flags = received::flags(socket.as_fd()).unwrap();
    assert_ne!(flags & SIGNALS, 0);
}

/// A start can fail after some of the devices are there.
#[test]
fn a_disk_from_the_start_is_locked_even_if_nobody_has_done_it() {
    let files = DeviceFiles::default();
    let file = new_file();
    let open = |file| {
        let flags = received::flags(AsFd::as_fd(&file)).unwrap();
        received::add_flag(AsFd::as_fd(&file), flags, libc::O_DIRECT).unwrap();
        Disk::new(file, DiskOptions::default()).unwrap()
    };
    let disk = open(open_again(&file, false));
    wait_until_unlocked(&file);
    let ready = ReadyDevice::from_disk(disk.clone(), &files).unwrap();
    assert!(is_locked(&file));
    assert_eq!(files.len(), 1);
    // Another device for the same one.
    let error = ReadyDevice::from_disk(disk.clone(), &files).unwrap_err();
    assert!(matches!(
        error,
        NotReady::Registration(NotRegistered::SameDisk)
    ));
    // The other reference still has it.
    drop(ready);
    assert_eq!(files.len(), 1);
    drop(disk);
    assert_eq!(files.len(), 0);

    // Somebody has locked it already, for the same open file or for another one.
    wait_until_unlocked(&file);
    let disk = open(open_again(&file, false));
    Disk::lock(disk.file().as_fd(), false).unwrap();
    drop(ReadyDevice::from_disk(disk, &files).unwrap());
    wait_until_unlocked(&file);
    let (disk, other) = (open(open_again(&file, false)), open_again(&file, false));
    Disk::lock(other.as_fd(), false).unwrap();
    let error = ReadyDevice::from_disk(disk, &files).unwrap_err();
    assert!(matches!(error, NotReady::Disk(DiskError::InUse { .. })));
    assert_eq!(files.len(), 0);
}
