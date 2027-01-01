//! Tests with real files. They are next to the test program, whose file system must support
//! direct I/O in units of 512 bytes.

mod threads;

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};

use super::host::{
    HostFile, allowed, check_alignment, examine, find_alignment, known_alignment_with,
};
use super::*;
use crate::filter::Evaluate;
use crate::lists;
use crate::seccomp;

const SIZE: u64 = 1 << 20;

#[test]
fn the_list_is_known() {
    let file = open(READ_WRITE, SIZE);
    let list = allowed(file.as_fd());
    lists::check("disk", &list, &[(file.as_raw_fd(), "DISK")]);
}

/// Opens a new file without a name.
fn open(access: libc::c_int, size: u64) -> File {
    let program = std::env::current_exe().unwrap();
    let directory = program.parent().unwrap();
    let mut options = OpenOptions::new();
    // The access mode of the options is always for reading and writing here. `O_TMPFILE` needs
    // that.
    options.read(true).write(true);
    options.custom_flags(libc::O_TMPFILE | libc::O_DIRECT);
    let file = options.open(directory).unwrap();
    file.set_len(size).unwrap();
    if access == libc::O_RDWR | libc::O_DIRECT {
        return file;
    }
    let path = format!("/proc/self/fd/{}", file.as_raw_fd());
    let mut options = OpenOptions::new();
    options.read(access & libc::O_ACCMODE != libc::O_WRONLY);
    options.write(access & libc::O_ACCMODE != libc::O_RDONLY);
    options.custom_flags(access & !libc::O_ACCMODE);
    options.open(path).unwrap()
}

const READ_WRITE: libc::c_int = libc::O_RDWR | libc::O_DIRECT;
const READ_ONLY: libc::c_int = libc::O_RDONLY | libc::O_DIRECT;

fn read_only() -> DiskOptions {
    DiskOptions {
        read_only: true,
        ..DiskOptions::default()
    }
}

#[test]
fn only_suitable_files_are_accepted() {
    let new = |file: File, options| Disk::new(file.into(), options);
    let usual = DiskOptions::default;
    let disk = new(open(READ_WRITE, SIZE), usual()).unwrap();
    assert_eq!(disk.size(), SIZE);
    new(open(READ_ONLY, 512), read_only()).unwrap();
    let error = |access, size, options| new(open(access, size), options).unwrap_err();
    for (access, options) in [
        (READ_ONLY, usual()),
        (libc::O_WRONLY | libc::O_DIRECT, usual()),
        (libc::O_WRONLY | libc::O_DIRECT, read_only()),
        (READ_WRITE, read_only()),
    ] {
        let error = error(access, SIZE, options);
        assert!(matches!(error, DiskError::Access { .. }), "{error}");
    }
    assert!(matches!(
        error(libc::O_RDWR, SIZE, usual()),
        DiskError::NotDirect
    ));
    assert!(matches!(
        error(READ_WRITE | libc::O_APPEND, SIZE, usual()),
        DiskError::Appends
    ));
    for size in [0, 511, SIZE + 1] {
        let error = error(READ_WRITE, size, usual());
        assert!(matches!(error, DiskError::Size { .. }), "{error}");
    }
    let large = DiskOptions {
        logical_block: 4096,
        ..usual()
    };
    let error = new(open(READ_WRITE, 512 * 9), large).unwrap_err();
    assert!(matches!(error, DiskError::Size { .. }), "{error}");
    let (pipe, _writer) = std::io::pipe().unwrap();
    // SAFETY: the call has no memory operand.
    let result = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_DIRECT) };
    assert_eq!(result, 0);
    let error = Disk::new(pipe.into(), read_only()).unwrap_err();
    assert!(matches!(error, DiskError::NotADisk), "{error}");
    for options in [
        DiskOptions {
            logical_block: 1024,
            ..usual()
        },
        DiskOptions {
            logical_block: 4096,
            physical_block: 512,
            ..usual()
        },
        DiskOptions {
            physical_block: 5000,
            ..usual()
        },
        DiskOptions {
            optimal_io: 512,
            ..usual()
        },
        DiskOptions {
            id: "x".repeat(21),
            ..usual()
        },
    ] {
        let error = new(open(READ_WRITE, SIZE), options).unwrap_err();
        assert!(matches!(error, DiskError::Option(_)), "{error}");
    }
}

#[test]
fn an_impossible_alignment_is_explained() {
    let check = |memory, offset, block| check_alignment(Alignment { memory, offset }, block);
    for (memory, offset, block) in [(4, 512, 512), (4096, 4096, 4096), (512, 512, 4096)] {
        check(memory, offset, block).unwrap();
    }
    let error = check(512, 4096, 512).unwrap_err().to_string();
    assert!(
        error.contains("positions and lengths in multiples of 4096 bytes")
            && error.contains("logical block of the disk is 512 bytes"),
        "{error}"
    );
    let error = check(8192, 512, 512).unwrap_err().to_string();
    assert!(error.contains("memory at multiples of 8192"), "{error}");
    for (memory, offset) in [(0, 512), (512, 0)] {
        let error = check(memory, offset, 512).unwrap_err();
        assert!(matches!(error, DiskError::NoDirectIo), "{error}");
    }
}

/// A host that only accepts one alignment, and does not tell which.
struct Strict(u64);

impl Storage for Strict {
    unsafe fn read(
        &self,
        _: BorrowedFd<'_>,
        ranges: &[libc::iovec],
        position: u64,
    ) -> io::Result<usize> {
        let [range] = ranges else { panic!() };
        let len = range.iov_len;
        if self.0 == 0 {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        let all = [position, len as u64, range.iov_base as u64];
        if all.iter().any(|n| !n.is_multiple_of(self.0)) {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        Ok(len)
    }
    unsafe fn write(&self, _: BorrowedFd<'_>, _: &[libc::iovec], _: u64) -> io::Result<usize> {
        panic!()
    }
    fn flush(&self, _: BorrowedFd<'_>) -> io::Result<()> {
        panic!()
    }
    fn zero(&self, _: BorrowedFd<'_>, _: u64, _: u64, _: bool) -> io::Result<bool> {
        panic!()
    }
    fn discard(&self, _: BorrowedFd<'_>, _: u64, _: u64) -> io::Result<bool> {
        panic!()
    }
}

/// Only with that error can the call work with an empty path. The thread `hotplug-check` may not do that.
#[test]
fn the_host_is_asked_with_a_path_only_if_it_needs_one() {
    let answer = || {
        // SAFETY: all bytes of this structure can be zero.
        let mut status: libc::statx = unsafe { std::mem::zeroed() };
        status.stx_mask = libc::STATX_DIOALIGN;
        status.stx_dio_mem_align = 4;
        status.stx_dio_offset_align = 512;
        status
    };
    let expected = Alignment {
        memory: 4,
        offset: 512,
    };
    for (first_error, paths) in [
        (None, &[None][..]),
        (Some(libc::EFAULT), &[None, Some(c"")]),
        (Some(libc::EIO), &[None]),
    ] {
        let mut asked = Vec::new();
        let result = known_alignment_with(|path| {
            asked.push(path.map(ToOwned::to_owned));
            match first_error {
                Some(error) if path.is_none() => Err(io::Error::from_raw_os_error(error)),
                _ => Ok(answer()),
            }
        });
        assert!(asked.iter().map(Option::as_deref).eq(paths.iter().copied()));
        match first_error {
            Some(libc::EIO) => assert_eq!(result.unwrap_err().raw_os_error(), first_error),
            _ => assert_eq!(result.unwrap(), Some(expected)),
        }
    }
}

#[test]
fn an_unknown_alignment_is_found_with_reads() {
    let file = File::open("/dev/null").unwrap();
    let find = |unit| find_alignment(&Strict(unit), file.as_fd(), SIZE);
    for (unit, expected) in [(1, 512), (512, 512), (2048, 2048), (4096, 4096)] {
        let expected = Alignment {
            memory: expected,
            offset: expected,
        };
        assert_eq!(find(unit).unwrap(), expected);
    }
    let error = find(8192).unwrap_err();
    assert!(matches!(error, DiskError::AlignmentUnknown(_)), "{error}");
    let error = find(0).unwrap_err();
    assert!(matches!(error, DiskError::Host(_)), "{error}");
    // The answer for a real file is one that works.
    let file: OwnedFd = open(READ_WRITE, SIZE).into();
    let told = examine(file.as_fd(), &DiskOptions::default())
        .unwrap()
        .alignment;
    let storage = HostFile {
        is_block_device: false,
    };
    let found = find_alignment(&storage, file.as_fd(), SIZE).unwrap();
    assert!(found.offset >= told.offset && found.memory >= told.memory);
}

/// The operations only need the system calls that the threads of a disk may make.
#[test]
fn the_operations_change_a_real_file() {
    let file = Arc::new(open(READ_WRITE, SIZE));
    let for_thread = Arc::clone(&file);
    let change = move || change_a_file(&for_thread);
    let thread = seccomp::spawn("disk", allowed(file.as_fd()), change).unwrap();
    thread.join().unwrap();
    assert_eq!(file.metadata().unwrap().len(), SIZE);
    // The cache of the host was not used, and the data is in the file for others.
    let reader = File::open(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
    let mut last = [0; 4096];
    reader.read_exact_at(&mut last, 16384).unwrap();
    assert_eq!(last, [0xab; 4096]);
}

fn change_a_file(file: &File) {
    let storage = HostFile {
        is_block_device: false,
    };
    let mut buffer = Buffer::new();
    let mut other = Buffer::new();
    let bytes = &mut buffer.get().unwrap()[..16384];
    let read = &mut other.get().unwrap()[..16384];
    bytes.fill(0xab);
    let mut expected = bytes.to_vec();
    let fd = file.as_fd();
    for _ in 0..2 {
        let ranges = {
            let (first, second) = bytes.split_at_mut(4096);
            [range(first), range(second)]
        };
        // SAFETY: the ranges belong to `buffer`.
        let count = unsafe { storage.write(fd, &ranges, 4096) }.unwrap();
        assert_eq!(count, 16384);
        storage.flush(fd).unwrap();
    }
    let check = |read: &mut [u8], expected: &[u8]| {
        // SAFETY: the range belongs to the buffer.
        let count = unsafe { storage.read(fd, &[range(read)], 4096) }.unwrap();
        assert_eq!(count, 16384);
        assert!(read == expected);
    };
    check(read, &expected);
    // Every file system of a test machine that we know supports holes.
    for (position, unmap) in [(4096, true), (8192, false)] {
        if storage.zero(fd, position, 4096, unmap).unwrap() {
            expected[position as usize - 4096..][..4096].fill(0);
        }
        check(read, &expected);
    }
    storage.discard(fd, 12288, 4096).unwrap();
    // The end of the file is a short read and no error.
    // SAFETY: the range belongs to the buffer.
    let count = unsafe { storage.read(fd, &[range(read)], SIZE - 4096) }.unwrap();
    assert_eq!(count, 4096);
    // The operations for block devices are allowed too, but this is none.
    let storage = HostFile {
        is_block_device: true,
    };
    let error = storage.discard(fd, 0, 4096).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ENOTTY));
}

/// Nobody sees at once that this is missing, but data would be lost.
#[test]
fn data_is_made_durable() {
    let storage = HostFile {
        is_block_device: false,
    };
    // The kernel refuses to flush a pipe, so this shows that it was asked.
    let (pipe, _writer) = std::io::pipe().unwrap();
    let error = storage.flush(pipe.as_fd()).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EINVAL));
}

/// A thread of a disk cannot use the other files of the process.
#[test]
fn the_threads_only_use_their_file() {
    let file = File::open("/dev/null").unwrap();
    let allowed = allowed(file.as_fd());
    let file = file.as_raw_fd() as u64;
    for call in [
        libc::SYS_preadv2,
        libc::SYS_pwritev2,
        libc::SYS_fdatasync,
        libc::SYS_fallocate,
    ] {
        assert!(allowed.permits(call, [file]));
        assert!(!allowed.permits(call, [file + 1]));
    }
    // Only BLKDISCARD.
    assert!(allowed.permits(libc::SYS_ioctl, [file, 0x1277]));
    assert!(!allowed.permits(libc::SYS_ioctl, [file + 1, 0x1277]));
    assert!(!allowed.permits(libc::SYS_ioctl, [file, 0x127f]));
}
