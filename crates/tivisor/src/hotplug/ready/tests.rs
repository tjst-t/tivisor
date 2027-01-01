//! Real files as disks. Real taps are in `virtio/tests/net/host_tap.rs`.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use super::*;
use crate::address_map::AddressMap;
use crate::host::Host;
use crate::lists;
use crate::pci::PciFunction;
use crate::received;
use crate::topology::Topology;
use crate::virtio::tests::net::unused_nic;
use crate::vm::VmBuilder;

const SIZE: u64 = 1 << 20;

/// The names of the devices that the host cannot create for a VM.
pub(crate) static NOT_CREATED: Mutex<Vec<String>> = Mutex::new(Vec::new());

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
    let identity = Disk::check_received(used.as_fd(), false).unwrap().identity;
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

/// The check can be over at any time. Nothing changes after the next look.
#[test]
fn a_canceled_check_does_not_change_the_file_any_more() {
    for looks_before in 0..3 {
        let files = DeviceFiles::default();
        let file = new_file();
        let copy = file.try_clone().unwrap();
        let mut looks = 0;
        let result = disk(file, false).check(&files, || {
            assert_eq!(files.len(), 1);
            looks += 1;
            // Each look allows one change, and not more.
            assert_eq!(is_direct(&copy), looks > 1);
            assert!(!is_locked(&copy));
            looks > looks_before
        });
        // Two looks for two changes.
        assert_eq!(looks, (looks_before + 1).min(2));
        assert_eq!(is_direct(&copy), looks_before > 0);
        if looks_before == 2 {
            assert!(is_locked(&copy));
            drop(result.unwrap());
        } else {
            assert!(matches!(result, Err(NotReady::Canceled)));
            wait_until_unlocked(&copy);
        }
        assert_eq!(files.len(), 0);
    }
}

/// Otherwise somebody with a duplicate could add a flag that the thread may not set. And another call
/// between the look and the change could take long.
#[test]
fn the_flags_are_not_read_again_for_a_change() {
    let files = DeviceFiles::default();
    let file = new_file();
    let copy = file.try_clone().unwrap();
    let flags = received::flags(copy.as_fd()).unwrap();
    let mut looks = 0;
    let ready = disk(file, false).check(&files, || {
        looks += 1;
        if looks == 1 {
            received::add_flag(copy.as_fd(), flags, libc::O_APPEND).unwrap();
        }
        false
    });
    // With the new flags, the file would be refused.
    drop(ready.unwrap());
    let now = received::flags(copy.as_fd()).unwrap();
    assert_eq!(now, flags | libc::O_DIRECT);
}

/// The thread may not set the flags of such a file, and would end the process.
#[test]
fn a_file_that_sends_signals_is_refused() {
    let files = DeviceFiles::default();
    let named = new_file();
    let path = format!("/proc/self/fd/{}", named.as_raw_fd());
    let mut options = OpenOptions::new();
    options.read(true).write(true).custom_flags(SIGNALS);
    let file = OwnedFd::from(options.open(path).unwrap());
    let copy = file.try_clone().unwrap();
    let flags = received::flags(copy.as_fd()).unwrap();
    assert_ne!(flags & SIGNALS, 0);
    let error = check(disk(file, false), &files).unwrap_err();
    assert!(matches!(error, NotReady::SendsSignals), "{error}");
    assert_eq!(received::flags(copy.as_fd()).unwrap(), flags);
    wait_until_unlocked(&copy);
    assert_eq!(files.len(), 0);
}

/// Nobody else can have a duplicate of a tap that the process has opened itself.
#[test]
fn a_nic_from_the_start_is_registered_if_somebody_else_has_opened_it() {
    for is_received in [false, true] {
        let files = DeviceFiles::default();
        let nic = unused_nic();
        let duplicate = DeviceFile::from(nic.file().try_clone().unwrap());
        let ready = ReadyDevice::from_nic(nic, is_received, &files).unwrap();
        assert_eq!(files.len(), usize::from(is_received));
        match (is_received, files.add_tap(&duplicate)) {
            (true, Err(NotRegistered::SameTap)) | (false, Ok(())) => {}
            (_, result) => panic!("{is_received} {result:?}"),
        }
        drop((ready, duplicate));
        assert_eq!(files.len(), 0);
    }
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

fn vm() -> Vm {
    let host = Host::open().unwrap();
    let map = AddressMap::direct_boot(4 << 20, host.guest_address_bits().unwrap()).unwrap();
    let vm = VmBuilder::new(&host, &map, Topology::one_package(1));
    vm.unwrap().build()
}

/// Each VM gets a device of its own, and the next one the same disk or interface.
#[test]
fn every_vm_gets_its_own_device() {
    let files = DeviceFiles::default();
    let disk = check(disk(new_file(), false), &files).unwrap();
    let nic = ReadyDevice::from_nic(unused_nic(), false, &files).unwrap();
    for ready in [&disk, &nic] {
        for _ in 0..2 {
            let vm = vm();
            let device = ready.connect(&vm).unwrap();
            // The calculation before the start of the device must not miss a BAR.
            let decoding = device.decoding();
            let bars = decoding.bars.iter().zip(0..);
            let bars = bars.filter_map(|(bar, number)| bar.map(|(bar, _)| (number, bar)));
            let expected = ReadyDevice::bars(3).map(|(id, bar)| {
                assert_eq!(id.slot, PciSlot::behind_port(3, 0));
                (id.bar, bar)
            });
            assert_eq!(bars.collect::<Vec<_>>(), expected);
            // The VM has it already.
            assert!(ready.connect(&vm).is_err());
        }
    }
    drop((disk, nic));
    // The threads for the I/O of a disk end a moment after their device and its VM (D-37). They have none
    // to wait for here.
    let start = Instant::now();
    while files.len() != 0 {
        assert!(start.elapsed() < Duration::from_secs(60), "{files:?}");
        thread::sleep(Duration::from_millis(1));
    }
}
