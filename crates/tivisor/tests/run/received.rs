//! Files that whoever starts the process has opened (5.3 in `docs/spec/05-isolation/02-design.md`).

use std::os::unix::net::UnixStream;

use super::*;
use pass::pass;
use unlocked::{can_lock, wait_until_unlocked};

const NUMBER: i32 = 970;

fn open(path: &Path, writable: bool) -> File {
    File::options()
        .read(true)
        .write(writable)
        .open(path)
        .unwrap()
}

/// `F_GETFL` of the open file.
fn flags(file: &File) -> i32 {
    // SAFETY: the call has no memory operand.
    unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) }
}

fn run_until_ready(command: &mut Command) -> (Process, JoinHandle<Vec<u8>>) {
    let mut process = Process::start(command);
    let output = wait_until_ready(&mut process, 1);
    (process, output)
}

/// The process cannot open any of its files. It starts Linux twice, because Linux restarts the VM.
#[test]
fn linux_starts_and_restarts_without_opening_a_file() {
    let files = disk_directory();
    let disk = files.file("disk", &[0; 1 << 20]);
    let linux = files.0.join("linux");
    let line = "console=ttyS0 panic=-1";
    let initramfs = boot::reboot_initramfs();
    efi::create_linux_disk(&linux, &kernel(), &initramfs, line);
    let kernel = files.file("kernel", &kernel());
    let initramfs = files.file("initramfs", &initramfs);
    for with_firmware in [false, true] {
        let kernel = File::open(if with_firmware {
            FIRMWARE.as_ref()
        } else {
            &*kernel
        });
        let (kernel, initramfs) = (kernel.unwrap(), File::open(&initramfs).unwrap());
        let mut command = if with_firmware {
            run_firmware("/dev/fd/971")
        } else {
            let mut command = tivisor(&["run", "--cpus=2", "--memory-mib=512"]);
            command.args(["--kernel", "/dev/fd/971"]);
            command.args(["--initramfs", "/proc/self/fd/972"]);
            command.args(["--cmdline", line]);
            pass(&mut command, &initramfs, 972);
            command
        };
        pass(&mut command, &kernel, 971);
        command.args(["--disk-with=fd=973", "--disk-with", "read-only,fd=974"]);
        let disks = [open(&disk, true), open(&linux, false)];
        pass(&mut command, &disks[0], 973);
        pass(&mut command, &disks[1], 974);
        only_descriptors::restrict(&mut command);
        let mut process = Process::start(&mut command);
        let output = wait_for_text(&mut process, boot::READY, 2);
        // The guest is not asked, because it does not know the button.
        process.signal(libc::SIGKILL);
        let (_, _, errors) = process.finish();
        let output = join(output);
        for part in ["[vda] 2048 512-byte", "[vdb] "] {
            assert!(output.contains(part), "no {part:?} in {output}");
        }
        assert!(errors.contains("restarts"), "{errors}");
    }

    // With the names of the same files, nothing would work. So the test really forbids it.
    for (name, file, others) in [
        ("--kernel", &kernel, &[][..]),
        ("--disk", &disk, &["--kernel", "/dev/fd/971"]),
        // This opens the file again too.
        (
            "--disk",
            &"/dev/fd/973".into(),
            &["--kernel", "/dev/fd/971"],
        ),
    ] {
        let mut command = tivisor(&["run", "--cpus=1", "--memory-mib=512"]);
        command.args(others).arg(name).arg(file);
        let (kernel, disk) = (File::open(&kernel).unwrap(), open(&disk, true));
        pass(&mut command, &kernel, 971);
        pass(&mut command, &disk, 973);
        only_descriptors::restrict(&mut command);
        let (code, _, errors) = Process::start(&mut command).finish();
        assert_eq!(code, Some(1), "{errors}");
        assert!(errors.contains("Permission denied"), "{errors}");
        let has_hint = errors.contains("--disk-with fd=N");
        assert_eq!(has_hint, file.starts_with("/dev/fd"), "{errors}");
    }
}

/// Whoever has opened the kernel can have read it.
#[test]
fn a_kernel_is_read_from_its_beginning_and_the_position_stays() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(power_off()));
    let mut kernel = File::open(kernel).unwrap();
    kernel.seek(SeekFrom::Start(1000)).unwrap();
    let mut command = run("/dev/fd/971".as_ref(), 1);
    pass(&mut command, &kernel, 971);
    only_descriptors::restrict(&mut command);
    let (code, _, errors) = Process::start(&mut command).finish();
    assert_eq!((code, &*errors), (Some(0), ""));
    assert_eq!(kernel.stream_position().unwrap(), 1000);
}

/// The lock and the flag come from the process. Both are gone only when nobody has the open file.
#[test]
fn the_process_locks_a_disk_that_it_receives() {
    let files = disk_directory();
    let kernel = files.file("kernel", &bzimage(wait()));
    let disk = files.file("disk", &[0; 4096]);
    for writable in [true, false] {
        for keeps_copy in [true, false] {
            for signal in [libc::SIGTERM, libc::SIGKILL] {
                let ours = open(&disk, writable);
                assert_eq!(flags(&ours) & libc::O_DIRECT, 0);
                let mut command = run(&kernel, 1);
                command.arg("--disk-with");
                command.arg(if writable {
                    "fd=970"
                } else {
                    "read-only,fd=970"
                });
                pass(&mut command, &ours, NUMBER);
                let copy = keeps_copy.then(|| ours.try_clone().unwrap());
                let (process, output) = run_until_ready(&mut command);
                drop(ours);
                let other = open(&disk, true);
                assert!(!can_lock(&other, libc::F_WRLCK));
                // Others can read what the guest only reads.
                assert_eq!(can_lock(&other, libc::F_RDLCK), !writable);
                can_lock(&other, libc::F_UNLCK);
                if signal == libc::SIGTERM && writable {
                    // The guest does not know the power button.
                    process.signal(libc::SIGTERM);
                    thread::sleep(Duration::from_millis(1100));
                }
                process.signal(signal);
                process.finish();
                join(output);
                if let Some(copy) = copy {
                    assert!(!can_lock(&other, libc::F_WRLCK));
                    assert_ne!(flags(&copy) & libc::O_DIRECT, 0);
                    drop(copy);
                }
                wait_until_unlocked(&other);
            }
        }
    }
}

/// Whoever starts the process can keep the disk locked, before and between two of them.
#[test]
fn a_disk_can_be_locked_with_the_same_open_file() {
    let files = disk_directory();
    let kernel = files.file("kernel", &bzimage(power_off()));
    let disk = files.file("disk", &[0; 4096]);
    let ours = open(&disk, true);
    assert!(can_lock(&ours, libc::F_WRLCK));
    let run_with = |number, file: &File| {
        let mut command = run(&kernel, 1);
        command.args(["--disk-with", number]);
        pass(&mut command, file, NUMBER);
        Process::start(&mut command).finish()
    };
    // Another mistake in between changes nothing.
    for number in ["fd=970", "read-only,fd=970", "fd=970"] {
        let (code, _, errors) = run_with(number, &ours);
        match number.starts_with("fd") {
            true => assert_eq!((code, &*errors), (Some(0), "")),
            false => {
                assert_eq!(code, Some(1));
                assert!(errors.contains("must be open only for reading"), "{errors}");
            }
        }
        assert!(!can_lock(&open(&disk, true), libc::F_WRLCK));
    }
    let (code, _, errors) = run_with("fd=970", &open(&disk, true));
    assert_eq!(code, Some(1));
    let expected = "error: cannot start the VM: cannot use the disk fd=970: somebody else uses it, \
                    probably another VM, or it is given twice\nhint: whoever locks the disk";
    assert!(errors.starts_with(expected), "{errors}");
}

/// A mistake of whoever has opened it has a reason that tells it. Files of the wrong kind stay as they
/// are.
#[test]
fn a_descriptor_that_cannot_be_a_disk_is_explained() {
    let files = disk_directory();
    let kernel = files.file("kernel", &bzimage(wait()));
    let disk = files.file("disk", &[0; 4096]);
    let odd = files.file("odd", &[0; 513]);
    let empty = files.file("empty", b"");
    let read_write = || File::options().read(true).write(true).clone();
    let not_a_disk = "neither a regular file nor a block device";
    let socket = UnixStream::pair().unwrap();
    let socket: File = OwnedFd::from(socket.0).into();
    let write_only = File::options().write(true).open(&disk).unwrap();
    let only_name = read_write().custom_flags(libc::O_PATH).open(&disk).unwrap();
    let appends = File::options().read(true).append(true).open(&disk).unwrap();
    let directory = File::open(&files.0).unwrap();
    for (options, file, expected) in [
        (
            "",
            &open(&disk, false),
            "must be open for reading and writing",
        ),
        ("", &write_only, "must be open for reading and writing"),
        ("read-only,", &write_only, "must be open only for reading"),
        (
            "read-only,",
            &open(&disk, true),
            "must be open only for reading",
        ),
        ("", &appends, "open for appending (O_APPEND)"),
        ("", &only_name, "only names a file (O_PATH)"),
        ("read-only,", &directory, not_a_disk),
        ("", &open("/dev/null".as_ref(), true), not_a_disk),
        ("", &socket, not_a_disk),
        ("", &open(&odd, true), "513 bytes is not a multiple"),
        ("", &open(&empty, true), "it is empty"),
    ] {
        let before = flags(file);
        let mut command = run(&kernel, 1);
        command.arg(format!("--disk-with={options}fd=970"));
        pass(&mut command, file, NUMBER);
        let (code, _, errors) = Process::start(&mut command).finish();
        assert_eq!(code, Some(1), "{errors}");
        let start = "error: cannot start the VM: cannot use the disk fd=970: ";
        assert!(errors.starts_with(start), "{errors}");
        assert!(errors.contains(expected), "{expected}: {errors}");
        // The size is only wrong for a disk.
        let is_prepared = ["513 bytes", "it is empty"]
            .iter()
            .any(|start| expected.starts_with(start));
        let added = if is_prepared { libc::O_DIRECT } else { 0 };
        assert_eq!(flags(file), before | added, "{expected}");
        wait_until_unlocked(&open(&disk, true));
    }
    // Nobody has opened it, although a file has this number when the disks are opened.
    for number in [3, 970] {
        let mut command = run(&kernel, 1);
        command.arg(format!("--disk-with=fd={number}"));
        let (code, _, errors) = Process::start(&mut command).finish();
        assert_eq!(code, Some(1), "{errors}");
        assert!(errors.contains("this descriptor is not open"), "{errors}");
    }
    // The other files.
    for option in ["--kernel", "--initramfs", "--firmware"] {
        let mut command = tivisor(&["run", "--cpus=1", "--memory-mib=256", option, "/dev/fd/970"]);
        match option {
            "--initramfs" => command.args(["--kernel", "/dev/fd/971"]),
            _ => command.args(["--disk-with=fd=972"]),
        };
        pass(&mut command, &write_only, NUMBER);
        let (kernel, disk) = (File::open(&kernel).unwrap(), open(&disk, true));
        pass(&mut command, &kernel, 971);
        pass(&mut command, &disk, 972);
        only_descriptors::restrict(&mut command);
        let (code, _, errors) = Process::start(&mut command).finish();
        assert_eq!(code, Some(1), "{errors}");
        let start = format!("error: cannot start the VM: cannot read {option} \"/dev/fd/970\": ");
        assert!(errors.starts_with(&start), "{errors}");
        let reason = "may not open it (Permission denied (os error 13)), and cannot read it with";
        assert!(errors.contains(reason), "{errors}");
    }
}

/// Two copies of a descriptor have the same lock, so that does not find the mistake.
#[test]
fn the_same_disk_twice_is_an_error() {
    let files = disk_directory();
    let image = bzimage(power_off());
    let kernel = files.file("kernel", &image);
    let path = files.file("disk", &[0; 4096]);
    let other = files.file("other", &[0; 4096]);
    let (writable, read_only) = (open(&path, true), open(&path, false));
    let same = "it is the same disk as --disk-with fd=970, and the guest can write to it";
    let by_path = OsString::from(&path);
    let in_use = "somebody else uses it";
    let written = "somebody else can write to it";
    let [first, second, first_ro, second_ro] =
        ["fd=970", "fd=971", "read-only,fd=970", "read-only,fd=971"].map(OsString::from);
    for (disks, copies, expected) in [
        (
            [("--disk-with", &first), ("--disk-with", &second)],
            [&writable; 2],
            Some(same),
        ),
        (
            [("--disk-with", &first), ("--disk", &by_path)],
            [&writable; 2],
            Some(in_use),
        ),
        (
            [("--disk", &by_path), ("--disk-with", &first)],
            [&writable; 2],
            Some(in_use),
        ),
        (
            [("--disk-with", &first), ("--read-only-disk", &by_path)],
            [&writable; 2],
            Some(written),
        ),
        (
            [("--disk", &by_path), ("--disk-with", &first_ro)],
            [&read_only; 2],
            Some(written),
        ),
        (
            [("--disk-with", &first), ("--disk-with", &second_ro)],
            [&writable, &read_only],
            Some(written),
        ),
        // Nobody writes, or they are two disks.
        (
            [("--disk-with", &first_ro), ("--disk-with", &second_ro)],
            [&read_only; 2],
            None,
        ),
        (
            [("--disk-with", &first_ro), ("--read-only-disk", &by_path)],
            [&read_only; 2],
            None,
        ),
        (
            [("--disk-with", &first), ("--disk-with", &second)],
            [&writable, &open(&other, true)],
            None,
        ),
    ] {
        let mut command = run(&kernel, 1);
        for (name, value) in disks {
            command.arg(name).arg(value);
        }
        pass(&mut command, copies[0], 970);
        pass(&mut command, copies[1], 971);
        let (code, _, errors) = Process::start(&mut command).finish();
        match expected {
            None => assert_eq!((code, &*errors), (Some(0), ""), "{disks:?}"),
            Some(expected) => {
                assert_eq!(code, Some(1), "{disks:?}: {errors}");
                assert!(errors.contains(expected), "{disks:?}: {errors}");
            }
        }
        for file in [&writable, &read_only] {
            can_lock(file, libc::F_UNLCK);
        }
    }
}
