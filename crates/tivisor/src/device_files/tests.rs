use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::OpenOptionsExt;
use std::thread;
use std::time::{Duration, Instant};

use super::*;
use crate::isolation::tests::alone;
use crate::seccomp::{self, Allowed};
use crate::virtio::Disk;

const TIMEOUT: Duration = Duration::from_secs(60);

fn null() -> DeviceFile {
    File::open("/dev/null").unwrap().into()
}

/// Identities of two files. The disks of the tests only look like them.
fn identities() -> [FileIdentity; 2] {
    let path = std::env::current_exe().unwrap();
    let directory = path.parent().unwrap();
    // Both are open at the same time. The second could otherwise get the number of the first.
    let files = [(); 2].map(|()| {
        let mut options = OpenOptions::new();
        options.write(true).custom_flags(libc::O_TMPFILE);
        options.open(directory).unwrap()
    });
    files.each_ref().map(|file| {
        let only_read = File::open(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
        let received = Disk::check_received(only_read.as_fd(), true).unwrap();
        // The other open file is the same one.
        assert!(Disk::check_received(file.as_fd(), true).is_err());
        received.identity
    })
}

#[test]
fn one_disk_has_one_device_that_writes() {
    let [one, other] = identities();
    for (first, second, expected) in [
        (false, false, false),
        (false, true, false),
        (true, false, false),
        (true, true, true),
    ] {
        let files = DeviceFiles::default();
        let [a, b, c] = [null(), null(), null()];
        files.add_disk(&a, one, first, 8).unwrap();
        files.add_disk(&b, other, false, 8).unwrap();
        let result = files.add_disk(&c, one, second, 8);
        match result {
            Ok(()) => assert!(expected, "{first} {second}"),
            Err(NotRegistered::SameDisk) => assert!(!expected, "{first} {second}"),
            Err(e) => panic!("{e}"),
        }
        assert_eq!(files.len(), 2 + usize::from(expected));
        // Both with the same disk have to go before somebody can write to it.
        drop(a);
        let d = null();
        assert_eq!(files.add_disk(&d, one, false, 8).is_ok(), !expected);
        drop((b, c, d));
        assert_eq!(files.len(), 0);
    }
}

/// A guest could otherwise get more threads by changing its disks than at the start.
#[test]
fn all_disks_together_have_a_limit_for_threads() {
    let [one, _] = identities();
    let files = DeviceFiles::default();
    let mut disks: Vec<_> = (0..4).map(|_| null()).collect();
    for disk in &disks {
        files.add_disk(disk, one, true, 64).unwrap();
    }
    let more = null();
    let error = files.add_disk(&more, one, true, 1).unwrap_err();
    assert!(matches!(error, NotRegistered::TooManyThreads), "{error}");
    assert!(error.to_string().contains("more than 256 threads"));
    assert_eq!(files.len(), 4);
    disks.pop();
    files.add_disk(&more, one, true, 64).unwrap();
}

#[test]
fn a_file_has_only_one_registration() {
    let [one, other] = identities();
    let (files, others) = (DeviceFiles::default(), DeviceFiles::default());
    let (disk, tap) = (null(), null());
    files.add_disk(&disk, one, true, 8).unwrap();
    files.add_tap(&tap).unwrap();
    for list in [&files, &others] {
        let error = list.add_disk(&disk, other, true, 8).unwrap_err();
        assert!(matches!(error, NotRegistered::SameDisk), "{error}");
        let error = list.add_tap(&tap).unwrap_err();
        assert!(matches!(error, NotRegistered::SameTap), "{error}");
    }
    assert_eq!((files.len(), others.len()), (2, 0));
    drop((disk, tap));
    assert_eq!(files.len(), 0);
}

#[test]
fn a_duplicate_of_a_tap_is_found_until_the_tap_closes() {
    let files = DeviceFiles::default();
    let first = null();
    let duplicate = DeviceFile::from(first.try_clone().unwrap());
    files.add_tap(&first).unwrap();
    let other = null();
    files.add_tap(&other).unwrap();
    let error = files.add_tap(&duplicate).unwrap_err();
    assert!(matches!(error, NotRegistered::SameTap), "{error}");
    assert_eq!(files.len(), 2);
    drop(first);
    files.add_tap(&duplicate).unwrap();
}

/// Some containers do not allow `kcmp`.
#[test]
fn a_host_that_does_not_compare_allows_one_tap() {
    let files = DeviceFiles::default();
    let result = {
        let files = files.clone();
        let mut allowed = Allowed::common();
        allowed.refuse(libc::SYS_kcmp, libc::EPERM);
        let disk = null();
        files.add_disk(&disk, identities()[0], false, 8).unwrap();
        let [first, second] = [null(), null()];
        seccomp::spawn("test", allowed, move || {
            // Nothing to compare it with.
            files.add_tap(&first).unwrap();
            let error = files.add_tap(&second).unwrap_err();
            drop(first);
            files.add_tap(&second).unwrap();
            drop(disk);
            error
        })
    };
    let error = result.unwrap().join().unwrap();
    let NotRegistered::Unknown(reason) = &error else {
        panic!("{error}");
    };
    assert_eq!(reason.raw_os_error(), Some(libc::EPERM));
    assert_eq!(files.len(), 0);
}

/// The number of a descriptor can be one of another file as soon as the close has begun.
#[test]
fn a_tap_that_is_being_closed_is_not_compared() {
    let files = DeviceFiles::default();
    let tap = null();
    files.add_tap(&tap).unwrap();
    let duplicate = DeviceFile::from(tap.try_clone().unwrap());
    tap.registration.get().unwrap().begin_close();
    files.add_tap(&duplicate).unwrap();
    assert_eq!(files.len(), 2);
    drop(tap);
    assert_eq!(files.len(), 1);
}

/// A socket whose close waits for the other side. It only ends when the other side does.
fn slow_to_close() -> (DeviceFile, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut ours = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (theirs, _) = listener.accept().unwrap();
    // More than the other side takes.
    ours.set_nonblocking(true).unwrap();
    while ours.write(&[0; 65536]).is_ok() {}
    ours.set_nonblocking(false).unwrap();
    let linger = libc::linger {
        l_onoff: 1,
        l_linger: 600,
    };
    // SAFETY: the kernel only reads the structure, which has this size.
    let result = unsafe {
        libc::setsockopt(
            ours.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            (&raw const linger).cast(),
            size_of_val(&linger) as libc::socklen_t,
        )
    };
    assert_eq!(result, 0);
    (OwnedFd::from(ours).into(), theirs)
}

/// The storage of a disk may not answer. Until the close is done, another device could write to the disk
/// at the same time as the host.
#[test]
fn a_disk_is_in_use_until_its_close_is_done() {
    let test = "a_disk_is_in_use_until_its_close_is_done";
    // A program that another test starts has the file for a moment, and then this is not the last close.
    alone(module_path!(), test, || {
        let [one, _] = identities();
        let files = DeviceFiles::default();
        let (file, mut other_side) = slow_to_close();
        files.add_disk(&file, one, false, 8).unwrap();
        let watched = file.watch();
        let (reader, mut other_end) = std::io::pipe().unwrap();
        // The thread reaches the close after this.
        let closing = thread::spawn(move || {
            other_end.write_all(&[1]).unwrap();
            drop(file);
        });
        let mut reader = reader;
        reader.read_exact(&mut [0]).unwrap();
        let next = null();
        for _ in 0..20 {
            thread::sleep(Duration::from_millis(5));
            let error = files.add_disk(&next, one, false, 8).unwrap_err();
            assert!(matches!(error, NotRegistered::SameDisk), "{error}");
            assert!(watched.is_open());
            assert!(!closing.is_finished());
        }
        // Reads the rest until the end, or ends the connection with an error. Both end the close.
        other_side.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut buffer = vec![0; 65536];
        while matches!(other_side.read(&mut buffer), Ok(1..)) {}
        drop(other_side);
        closing.join().unwrap();
        assert!(!watched.is_open());
        files.add_disk(&next, one, false, 8).unwrap();
        assert_eq!(files.len(), 1);
    });
}

/// The close of a tap has no such end for others. Its number is not a file of this process any more, or
/// already another one.
#[test]
fn a_tap_that_closes_slowly_does_not_keep_others_out() {
    let test = "a_tap_that_closes_slowly_does_not_keep_others_out";
    // As above.
    alone(module_path!(), test, || {
        let files = DeviceFiles::default();
        let (tap, other_side) = slow_to_close();
        files.add_tap(&tap).unwrap();
        let closing = thread::spawn(move || drop(tap));
        let end = Instant::now() + TIMEOUT;
        while !matches!(files.lock().known[..], [(_, Known::Tap(None))]) {
            assert!(Instant::now() < end, "the number is still there");
            thread::sleep(Duration::from_millis(1));
        }
        // The close itself comes a moment later.
        for _ in 0..20 {
            thread::sleep(Duration::from_millis(5));
            files.add_tap(&null()).unwrap();
            assert_eq!(files.len(), 1);
            assert!(!closing.is_finished());
        }
        // Its data was not read, so this ends the connection with an error, and the close.
        drop(other_side);
        closing.join().unwrap();
        assert_eq!(files.len(), 0);
    });
}

/// While one thread closes a disk, others try to add it. They fail, or succeed after the close.
#[test]
fn a_disk_that_is_closed_and_added_at_the_same_time_has_one_device() {
    let [one, _] = identities();
    let files = DeviceFiles::default();
    let end = Instant::now() + Duration::from_millis(300);
    let add = || {
        let mut count = 0;
        while Instant::now() < end {
            let file = null();
            match files.add_disk(&file, one, false, 8) {
                Ok(()) => {
                    count += 1;
                    assert_eq!(files.len(), 1);
                }
                Err(NotRegistered::SameDisk) => {}
                Err(e) => panic!("{e}"),
            }
        }
        count
    };
    let count: u32 = thread::scope(|scope| {
        let threads = [(); 4].map(|()| scope.spawn(add));
        threads.map(|thread| thread.join().unwrap()).iter().sum()
    });
    assert!(count > 1, "{count}");
    assert_eq!(files.len(), 0);
}
