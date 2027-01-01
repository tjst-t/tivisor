use std::ffi::CString;
use std::fs::{self, File};
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::Command;
use std::thread;

use super::*;
use crate::directory::Directory;
use crate::filter::Evaluate;
use crate::lists;

const NOTHING: Parts = Parts {
    disks: false,
    nics: false,
    new_disks: false,
    new_nics: false,
    restore: false,
    variables: false,
    renews_variables: false,
    api: false,
    remove_socket: false,
    ownership: None,
};
const EVERYTHING: Parts = Parts {
    disks: true,
    nics: true,
    new_disks: false,
    new_nics: false,
    restore: true,
    variables: true,
    renews_variables: false,
    api: true,
    remove_socket: true,
    ownership: None,
};

/// The VM can also get disks and network interfaces while it runs.
const EVERYTHING_AND_NEW_DEVICES: Parts = Parts {
    new_disks: true,
    new_nics: true,
    ..EVERYTHING
};

fn check(result: libc::c_int) -> io::Result<()> {
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Runs a test of a module in a process of its own, because it restricts the whole process. For
/// example, other tests could not look at the pages of their RAM any more.
#[track_caller]
pub(crate) fn alone(module: &str, test: &str, run: impl FnOnce()) {
    const VARIABLE: &str = "TIVISOR_TEST_ALONE";
    if std::env::var_os(VARIABLE).is_some() {
        return run();
    }
    let (_, module) = module.split_once("::").unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--include-ignored", "--exact", "--nocapture"])
        .arg(format!("{module}::{test}"))
        .env(VARIABLE, "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    println!("{text}{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{}", output.status);
    // With a wrong name, there would be no test.
    assert!(text.contains("1 passed"));
}

/// The kernel uses the strictest list. So one of a thread that has more than the one of the
/// process does not work.
///
/// Every start of a VM checks this too. This is for the threads that only a VM with network
/// interfaces has, because they need a privilege.
pub(crate) fn check_list_of_nics(allowed: &Allowed, only_for_restore: bool) {
    let has_all = |nics, restore| {
        let list = calls_of_the_process(Parts {
            nics,
            restore,
            ..NOTHING
        });
        list.missing(allowed).is_empty()
    };
    assert!(has_all(true, true));
    assert_eq!(has_all(true, false), !only_for_restore);
    assert!(!has_all(false, true));
}

/// These are the border for a guest that has taken over the process.
#[test]
fn the_lists_of_the_process_are_known() {
    lists::check("process", &calls_of_the_process(NOTHING), &[]);
    let everything = Parts {
        ownership: Some(7),
        ..EVERYTHING
    };
    let list = calls_of_the_process(everything);
    lists::check("process with everything", &list, &[(7, "RECORD")]);
    for (title, new_disks, new_nics) in [
        ("process with new disks", true, false),
        ("process with new network interfaces", false, true),
    ] {
        // The list also has what such a device needs later, although there is none at the start.
        let parts = Parts::new(&Uses {
            new_disks,
            new_nics,
            ..Uses::default()
        });
        lists::check(title, &calls_of_the_process(parts), &[]);
    }
    let list = calls_of_the_process(Parts {
        variables: true,
        renews_variables: true,
        ..NOTHING
    });
    lists::check("process with keep", &list, &[]);
}

/// No thread can get to another file, process or program, or to the network.
#[test]
fn nothing_leads_out_of_the_process() {
    const KILLED: u32 = libc::SECCOMP_RET_KILL_PROCESS;
    const NO_ACCESS: u32 = libc::SECCOMP_RET_ERRNO | libc::EACCES as u32;
    for parts in [NOTHING, EVERYTHING, EVERYTHING_AND_NEW_DEVICES] {
        let list = calls_of_the_process(parts);
        for call in [
            // Files
            libc::SYS_open,
            libc::SYS_creat,
            libc::SYS_openat2,
            libc::SYS_open_by_handle_at,
            libc::SYS_open_tree,
            libc::SYS_mkdir,
            libc::SYS_mkdirat,
            libc::SYS_mknod,
            libc::SYS_mknodat,
            libc::SYS_link,
            libc::SYS_linkat,
            libc::SYS_symlink,
            libc::SYS_symlinkat,
            libc::SYS_rename,
            libc::SYS_renameat,
            libc::SYS_renameat2,
            libc::SYS_unlinkat,
            libc::SYS_rmdir,
            libc::SYS_truncate,
            libc::SYS_chmod,
            libc::SYS_fchmodat,
            libc::SYS_chown,
            libc::SYS_mount,
            libc::SYS_chroot,
            // Processes and programs
            libc::SYS_fork,
            libc::SYS_vfork,
            libc::SYS_execve,
            libc::SYS_execveat,
            libc::SYS_kill,
            libc::SYS_tkill,
            libc::SYS_rt_sigqueueinfo,
            libc::SYS_ptrace,
            libc::SYS_process_vm_readv,
            libc::SYS_process_vm_writev,
            libc::SYS_pidfd_open,
            libc::SYS_pidfd_getfd,
            libc::SYS_unshare,
            libc::SYS_setns,
            // Network
            libc::SYS_socket,
            libc::SYS_socketpair,
            libc::SYS_connect,
            libc::SYS_bind,
            libc::SYS_listen,
            libc::SYS_sendmsg,
            // Large parts of the kernel
            libc::SYS_io_uring_setup,
            libc::SYS_bpf,
            libc::SYS_perf_event_open,
            libc::SYS_userfaultfd,
            libc::SYS_keyctl,
            libc::SYS_add_key,
        ] {
            assert_eq!(list.action_of(call, []), KILLED, "{call}");
        }
        for call in [
            libc::SYS_openat,
            libc::SYS_getcwd,
            libc::SYS_readlink,
            libc::SYS_statx,
        ] {
            assert_eq!(list.action_of(call, []), NO_ACCESS, "{call}");
        }
    }
}

/// The rest of the process continues to work with the threads of the C library.
#[test]
fn new_threads_are_possible_but_no_processes() {
    let list = calls_of_the_process(EVERYTHING);
    // What the C library uses, with and without what older ones add.
    let thread = 0x003d_0f00;
    assert!(list.permits(libc::SYS_clone, [thread]));
    assert!(list.permits(libc::SYS_clone, [thread | libc::CLONE_DETACHED as u64]));
    for flags in [
        0,
        libc::SIGCHLD as u64,
        libc::CLONE_VM as u64,
        thread & !(libc::CLONE_THREAD as u64),
        thread | libc::CLONE_VFORK as u64,
        thread | libc::CLONE_PTRACE as u64,
        thread | libc::CLONE_NEWUSER as u64,
        thread | libc::CLONE_NEWNS as u64,
        thread | libc::CLONE_NEWNET as u64,
        thread | libc::CLONE_PIDFD as u64,
        thread | 1 << 32,
    ] {
        assert!(!list.permits(libc::SYS_clone, [flags]), "{flags:#x}");
    }
    // The C library then uses the other one.
    let missing = libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32;
    assert_eq!(list.action_of(libc::SYS_clone3, [1, 88]), missing);
}

#[test]
fn arguments_that_give_more_access_are_not_permitted() {
    let list = calls_of_the_process(EVERYTHING);
    let upper = 1 << 32;
    let permits = |call, arguments: [u64; 5]| list.permits(call, arguments);

    // Memory never becomes executable, also not that of a file.
    let executable = libc::PROT_EXEC as u64;
    for (protection, expected) in [
        (0, true),
        (3, true),
        (executable, false),
        (executable | 1, false),
        (executable | 3, false),
        (upper, false),
    ] {
        for file in [7, u64::MAX] {
            let arguments = [0, 4096, protection, 1, file];
            assert_eq!(permits(libc::SYS_mmap, arguments), expected, "{protection}");
            assert_eq!(permits(libc::SYS_mprotect, arguments), expected);
        }
    }

    // Only the threads of this process, and only the signals that they expect.
    let process = u64::from(std::process::id());
    let without_api = calls_of_the_process(NOTHING);
    for signal in 0..65 {
        let expected = [libc::SIGABRT, libc::SIGUSR1].contains(&(signal as i32));
        let to_thread = [process, 1, signal, 0, 0];
        assert_eq!(without_api.permits(libc::SYS_tgkill, to_thread), expected);
        // The management API asks for the end of the process.
        let expected = expected || signal as i32 == libc::SIGUSR2;
        assert_eq!(
            permits(libc::SYS_tgkill, [process, 1, signal, 0, 0]),
            expected
        );
        assert!(!permits(libc::SYS_tgkill, [process + 1, 1, signal, 0, 0]));
    }

    // Not `PR_SET_DUMPABLE`, which makes the memory readable for others again.
    for option in (0..100).chain([libc::PR_SET_VMA as u64]) {
        let expected = [
            libc::PR_SET_NAME,
            libc::PR_SET_NO_NEW_PRIVS,
            libc::PR_SET_VMA,
        ]
        .contains(&(option as i32));
        assert_eq!(
            permits(libc::SYS_prctl, [option, 0, 0, 0, 0]),
            expected,
            "{option}"
        );
    }

    // `F_SETFL` and `F_SETOWN`, for example, can send signals.
    for command in 0..1100 {
        let expected = [libc::F_GETFD, libc::F_ADD_SEALS].contains(&(command as i32));
        let arguments = [7, command, 0, 0, 0];
        let is_permitted = without_api.permits(libc::SYS_fcntl, arguments);
        assert_eq!(is_permitted, expected, "{command}");
        // A save looks at the flags of the files that a client sends.
        let expected = expected || command as i32 == libc::F_GETFL;
        assert_eq!(permits(libc::SYS_fcntl, arguments), expected, "{command}");
    }

    // Only stricter rules, and not what lets another process decide.
    let filter = u64::from(libc::SECCOMP_SET_MODE_FILTER);
    assert!(permits(libc::SYS_seccomp, [filter, 0, 1, 0, 0]));
    for arguments in [
        [0, 0],
        [filter, libc::SECCOMP_FILTER_FLAG_NEW_LISTENER],
        [2, 0],
    ] {
        let [operation, flags] = arguments;
        assert!(!permits(libc::SYS_seccomp, [operation, flags, 1, 0, 0]));
    }

    // No other program inherits a connection.
    let accept = |flags: libc::c_int| permits(libc::SYS_accept4, [7, 0, 0, flags as u64, 0]);
    assert!(accept(libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK));
    assert!(!accept(libc::SOCK_NONBLOCK));

    // Reads only take signals. All data has other calls, or comes from a disk.
    for (len, expected) in [(8, true), (0, false), (9, false), (upper | 8, false)] {
        assert_eq!(permits(libc::SYS_read, [7, 0, len, 0, 0]), expected);
    }
}

/// Everything besides KVM, and the parts of KVM that TiVisor does not use, stays closed.
#[test]
fn only_the_known_operations_are_permitted() {
    let nothing = calls_of_the_process(NOTHING);
    let everything = calls_of_the_process(EVERYTHING);
    let permits = |list: &Allowed, number| list.permits(libc::SYS_ioctl, [7, u64::from(number)]);
    for number in OPERATIONS.into_iter().chain([0xae80, 0x4020_aea5]) {
        assert!(permits(&nothing, number), "{number:#x}");
    }
    for (number, part) in [
        (0x1277, "disks"), // BLKDISCARD
        (libc::TUNSETOFFLOAD as u32, "nics"),
        (libc::TUNGETIFF as u32, "nics and restore"),
        (libc::TUNSETVNETHDRSZ as u32, "nics and restore"),
    ]
    .into_iter()
    .chain(RESTORE_OPERATIONS.map(|number| (number, "restore")))
    {
        assert!(!permits(&nothing, number), "{part}");
        assert!(permits(&everything, number), "{part}");
    }
    // Only a restore uses them with the restrictions.
    for (nics, restore) in [(true, false), (false, true)] {
        let one = calls_of_the_process(Parts {
            nics,
            restore,
            ..NOTHING
        });
        for operation in [libc::TUNGETIFF, libc::TUNSETVNETHDRSZ] {
            assert!(!permits(&one, operation as u32), "{nics} {restore}");
        }
    }
    for number in [
        0x5412,                 // TIOCSTI, input for a terminal
        libc::TUNSETIFF as u32, // another network interface
        0x1272,                 // BLKGETSIZE64
        0x127f,                 // BLKZEROOUT
        0x2285,                 // SG_IO, commands for a disk
        0xc00c_aee0,            // KVM_CREATE_DEVICE
        0xc040_aed4,            // KVM_CREATE_GUEST_MEMFD
        0x4020_ae46 | 1 << 31,
        0x9401,
    ] {
        assert!(!permits(&everything, number), "{number:#x}");
    }
}

/// What the check of a new device can do in addition, which other processes cannot.
#[test]
fn new_devices_need_no_access_to_other_files_or_processes() {
    let all = calls_of_the_process(EVERYTHING_AND_NEW_DEVICES);
    let before = calls_of_the_process(EVERYTHING);
    let process = u64::from(std::process::id());
    let is_allowed = |list: &Allowed, call, arguments: [u64; 5]| {
        list.action_of(call, arguments) == libc::SECCOMP_RET_ALLOW
    };
    let open_file = libc::AT_EMPTY_PATH as u64;
    let changed = (libc::O_RDWR | libc::O_DIRECT) as u64;
    let [set, lock] = [libc::F_SETFL, libc::F_OFD_SETLK].map(|command| command as u64);
    for (call, arguments, expected) in [
        (libc::SYS_statx, [7, 0, open_file, 0, 0], true),
        // A path, also if it is not relative to the file, and more or fewer flags.
        (libc::SYS_statx, [7, 1, open_file, 0, 0], false),
        (libc::SYS_statx, [7, 1 << 32, open_file, 0, 0], false),
        (libc::SYS_statx, [7, 0, 0, 0, 0], false),
        (libc::SYS_statx, [7, 0, open_file | 0x100, 0, 0], false),
        (libc::SYS_fcntl, [7, lock, 1, 0, 0], true),
        (libc::SYS_fcntl, [7, set, changed, 0, 0], true),
        // Signals to others.
        (
            libc::SYS_fcntl,
            [7, set, changed | libc::O_ASYNC as u64, 0, 0],
            false,
        ),
        (libc::SYS_fcntl, [7, libc::F_SETOWN as u64, 1, 0, 0], false),
        (libc::SYS_fcntl, [7, libc::F_SETLK as u64, 1, 0, 0], false),
        (libc::SYS_kcmp, [process, process, 0, 7, 8], true),
        // Other processes, and the order of addresses in the kernel (`KCMP_VM` and others).
        (libc::SYS_kcmp, [process + 1, process, 0, 7, 8], false),
        (libc::SYS_kcmp, [process, process + 1, 0, 7, 8], false),
        (libc::SYS_kcmp, [process, process, 1, 7, 8], false),
        (libc::SYS_kcmp, [process, process, 2, 7, 8], false),
    ] {
        let text = format!("{call} {arguments:x?}");
        assert_eq!(is_allowed(&all, call, arguments), expected, "{text}");
        assert!(!is_allowed(&before, call, arguments), "{text}");
    }
}

/// Only Landlock limits which files are removed.
#[test]
fn no_file_can_be_removed_without_landlock() {
    for (files, is_permitted) in [
        (allowed_files(&Uses::default()), true),
        (Err(io::ErrorKind::Unsupported.into()), false),
    ] {
        let all = Restrictions::new(EVERYTHING, files);
        assert_eq!(all.calls.permits(libc::SYS_unlink, [0; 3]), is_permitted);
    }
}

/// With the record, a thread can open and replace files, but only in its directory. Names with `..`
/// lead out of it, so this needs Landlock too.
#[test]
fn only_the_files_of_the_record_can_be_opened_and_only_with_landlock() {
    const DIRECTORY: u64 = 7;
    /// `AT_FDCWD`, as the C library passes it.
    const ANYWHERE: u64 = -100_i64 as u64;
    let parts = Parts {
        ownership: Some(DIRECTORY as RawFd),
        ..NOTHING
    };
    let calls = calls_of_the_process(parts);
    let nothing = calls_of_the_process(NOTHING);
    // Some of them get an error instead of a signal.
    let permits = |list: &Allowed, call, arguments| {
        list.action_of(call, arguments) == libc::SECCOMP_RET_ALLOW
    };
    for (call, arguments, is_permitted) in [
        (libc::SYS_openat, [DIRECTORY, 1, 0, 0], true),
        (libc::SYS_openat, [DIRECTORY + 1, 1, 0, 0], false),
        (libc::SYS_openat, [ANYWHERE, 1, 0, 0], false),
        (libc::SYS_renameat, [DIRECTORY, 1, DIRECTORY, 1], true),
        (libc::SYS_renameat, [DIRECTORY, 1, ANYWHERE, 1], false),
        (libc::SYS_renameat, [ANYWHERE, 1, DIRECTORY, 1], false),
        (libc::SYS_unlinkat, [DIRECTORY, 1, 0, 0], true),
        (libc::SYS_unlinkat, [ANYWHERE, 1, 0, 0], false),
        (
            libc::SYS_unlinkat,
            [DIRECTORY, 1, libc::AT_REMOVEDIR as u64, 0],
            false,
        ),
        (libc::SYS_fsync, [8, 0, 0, 0], true),
        (libc::SYS_flock, [8, 0, 0, 0], true),
        (libc::SYS_unlink, [1, 0, 0, 0], false),
    ] {
        assert_eq!(permits(&calls, call, arguments), is_permitted, "{call}");
        // `fstat`, for example, has always been possible.
        assert!(!permits(&nothing, call, arguments), "{call}");
    }
    assert_eq!(calls.missing(&nothing), [""; 0]);

    let without = Restrictions::new(parts, Err(io::ErrorKind::Unsupported.into()));
    let open = [DIRECTORY, 1, 0, 0];
    assert!(!permits(&without.calls, libc::SYS_openat, open));
    let with = Restrictions::new(parts, allowed_files(&Uses::default()));
    assert!(permits(&with.calls, libc::SYS_openat, open));
}

/// Each part of a VM gets what it needs, and only if the VM has it.
#[test]
fn a_vm_without_a_part_has_less() {
    let nothing = calls_of_the_process(NOTHING);
    let accepted = (libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK) as u64;
    let peer = [7, libc::SOL_SOCKET as u64, libc::SO_PEERCRED as u64, 0];
    for (parts, call, arguments) in [
        (
            Parts {
                disks: true,
                ..NOTHING
            },
            libc::SYS_preadv2,
            [0; 4],
        ),
        (
            Parts {
                disks: true,
                ..NOTHING
            },
            libc::SYS_pwritev2,
            [0; 4],
        ),
        (
            Parts {
                disks: true,
                ..NOTHING
            },
            libc::SYS_fdatasync,
            [0; 4],
        ),
        (
            Parts {
                disks: true,
                ..NOTHING
            },
            libc::SYS_fallocate,
            [0; 4],
        ),
        (
            Parts {
                nics: true,
                ..NOTHING
            },
            libc::SYS_readv,
            [0; 4],
        ),
        (
            Parts {
                nics: true,
                ..NOTHING
            },
            libc::SYS_writev,
            [0; 4],
        ),
        (
            Parts {
                restore: true,
                ..NOTHING
            },
            libc::SYS_lseek,
            [0; 4],
        ),
        (
            Parts {
                api: true,
                ..NOTHING
            },
            libc::SYS_accept4,
            [0, 0, 0, accepted],
        ),
        (
            Parts {
                api: true,
                ..NOTHING
            },
            libc::SYS_getsockopt,
            peer,
        ),
        (
            Parts {
                remove_socket: true,
                ..NOTHING
            },
            libc::SYS_unlink,
            [0; 4],
        ),
        (
            Parts {
                remove_socket: true,
                ..NOTHING
            },
            libc::SYS_lstat,
            [0; 4],
        ),
    ] {
        assert!(!nothing.permits(call, arguments), "{call}");
        let list = calls_of_the_process(parts);
        assert!(list.permits(call, arguments), "{call}");
        assert_eq!(list.missing(&nothing), [""; 0]);
    }
}

/// This finds a call that somebody has added only to the list of a thread. Without it, the kernel
/// would end the process when the thread makes the call.
#[test]
#[cfg(debug_assertions)]
fn a_thread_that_needs_more_than_the_process_is_a_defect() {
    let result = thread::spawn(|| {
        let _isolation = Isolation::begin(&Uses::default()).unwrap();
        seccomp::spawn("first", Allowed::common(), || {}).unwrap();
        let mut allowed = Allowed::common();
        allowed.add(libc::SYS_uname, []);
        drop(seccomp::spawn("second", allowed, || {}));
    })
    .join();
    let message = *result.unwrap_err().downcast::<String>().unwrap();
    assert!(message.contains("of the thread second: "), "{message}");
}

/// A thread that creates threads passes on what it knows. Otherwise the check above would not see their
/// lists, and without the isolation they would restrict themselves nevertheless.
#[test]
fn a_thread_passes_its_restrictions_on() {
    let calls = calls_of_the_process(NOTHING);
    let all = Arc::new(Restrictions {
        calls: calls.clone(),
        files: Err(io::ErrorKind::Unsupported.into()),
    });
    let mut too_much = Allowed::common();
    too_much.add(libc::SYS_uname, []);
    // How the thread of the first one sees it, and whether the others could make this call.
    let next = |first: NewThread| {
        let (own, too_much) = (calls.clone(), too_much.clone());
        let thread = thread::spawn(move || {
            first.apply(&own).unwrap();
            assert!(new_thread_may(&Allowed::common()));
            let next = for_new_thread("next", &Allowed::common());
            (next, new_thread_may(&too_much))
        });
        thread.join().unwrap()
    };
    for first in [
        NewThread::Everything(Arc::clone(&all)),
        NewThread::Inherits(all),
    ] {
        assert!(matches!(next(first), (NewThread::Inherits(_), false)));
    }
    // Here the thread itself is restricted, but nobody knows which threads come next.
    let own = next(NewThread::OnlyOwnList);
    assert!(matches!(own, (NewThread::OnlyOwnList, true)));
    let off = next(NewThread::OnlyNecessaryList);
    assert!(matches!(off, (NewThread::OnlyNecessaryList, true)));
}

/// Most threads have a list that also refuses to open files. So nothing would tell if Landlock was
/// missing. This list does not refuse it.
#[test]
fn a_thread_that_restricts_itself_also_uses_landlock() {
    let mut calls = calls_of_the_process(NOTHING);
    calls.add(libc::SYS_openat, []);
    let open = |files| {
        let all = Arc::new(Restrictions {
            calls: calls.clone(),
            files,
        });
        let own = calls.clone();
        let thread = thread::spawn(move || {
            NewThread::Everything(all).apply(&own).unwrap();
            File::open("/dev/null").map(drop).map_err(|e| e.kind())
        });
        thread.join().unwrap()
    };
    assert_eq!(open(Err(io::ErrorKind::Unsupported.into())), Ok(()));
    let refused = Err(io::ErrorKind::PermissionDenied);
    assert_eq!(open(allowed_files(&Uses::default())), refused);
}

/// Without the list of system calls, which would refuse most of these before.
#[test]
fn landlock_only_leaves_the_removal_of_files_in_one_directory() {
    let directory = Directory::for_sockets();
    let (inside, outside) = (directory.0.join("inside"), directory.0.join("outside"));
    for directory in [&inside, &outside] {
        fs::create_dir_all(directory.join("empty")).unwrap();
        for name in ["file", "other", "empty/file"] {
            fs::write(directory.join(name), "data").unwrap();
        }
        fs::create_dir(directory.join("no-files")).unwrap();
    }
    let mut open = File::options()
        .append(true)
        .open(outside.join("file"))
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();

    let mut rules = Ruleset::new().unwrap();
    rules.allow_remove(&File::open(&inside).unwrap()).unwrap();
    let thread = thread::spawn(move || {
        no_new_privileges().unwrap();
        rules.apply().unwrap();
        let refused = |what: &str, path: &Path, result: io::Result<()>| {
            let kind = result.map_err(|e| e.kind());
            assert_eq!(
                kind,
                Err(io::ErrorKind::PermissionDenied),
                "{what} {path:?}"
            );
        };
        for directory in [&inside, &outside] {
            let (file, new) = (directory.join("file"), directory.join("new"));
            refused("read", &file, File::open(&file).map(drop));
            let write = File::options().write(true).open(&file);
            refused("write", &file, write.map(drop));
            refused("list", directory, fs::read_dir(directory).map(drop));
            refused("create", &new, File::create_new(&new).map(drop));
            refused("create a directory", &new, fs::create_dir(&new));
            refused("create a link", &new, symlink("file", &new));
            refused("rename", &file, fs::rename(&file, &new));
            refused("create a socket", &new, UnixListener::bind(&new).map(drop));
            let name = CString::new(new.as_os_str().as_bytes()).unwrap();
            // SAFETY: the name is a valid string.
            let result = check(unsafe { libc::mkfifo(name.as_ptr(), 0o600) });
            refused("create a pipe", &new, result);
            let name = CString::new(file.as_os_str().as_bytes()).unwrap();
            // SAFETY: the name is a valid string.
            let result = check(unsafe { libc::truncate(name.as_ptr(), 0) });
            refused("truncate", &file, result);
            let empty = directory.join("no-files");
            refused("remove a directory", &empty, fs::remove_dir(&empty));
        }
        for name in ["file", "empty/file"] {
            let file = outside.join(name);
            refused("remove", &file, fs::remove_file(&file));
            fs::remove_file(inside.join(name)).unwrap();
        }
        let program = Command::new("/bin/true").status();
        refused("execute", "/bin/true".as_ref(), program.map(drop));
        refused(
            "connect",
            "".as_ref(),
            TcpStream::connect(address).map(drop),
        );
        let bind = TcpListener::bind("127.0.0.1:0");
        refused("bind", "".as_ref(), bind.map(drop));
        // What was open stays usable.
        open.write_all(b" and more").unwrap();
        outside.join("file")
    });
    let file = thread.join().unwrap();
    // Only for that thread.
    assert_eq!(fs::read(file).unwrap(), b"data and more");
}

/// This is the only limit for a thread that has been taken over: the names in the system calls are
/// its own.
#[test]
fn landlock_only_leaves_regular_files_in_the_directory_of_the_record() {
    let directory = Directory::for_sockets();
    let (inside, outside) = (directory.0.join("inside"), directory.0.join("outside"));
    for directory in [&inside, &outside] {
        fs::create_dir_all(directory.join("empty")).unwrap();
        fs::write(directory.join("file"), "data").unwrap();
    }
    let store = FileStore::open(&inside).unwrap();
    let rules = allowed_files(&Uses {
        ownership: Some(&store),
        ..Uses::default()
    });
    let rules = rules.unwrap();
    let thread = thread::spawn(move || {
        no_new_privileges().unwrap();
        rules.apply().unwrap();
        let (file, new) = (inside.join("file"), inside.join("new"));
        fs::write(&new, "more").unwrap();
        fs::rename(&new, &file).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"more");

        let refused = |what: &str, result: io::Result<()>| {
            let kind = result.map_err(|e| e.kind());
            assert_eq!(kind, Err(io::ErrorKind::PermissionDenied), "{what}");
        };
        refused("list", fs::read_dir(&inside).map(drop));
        refused("create a directory", fs::create_dir(&new));
        refused("create a link", symlink("file", &new));
        refused("create a socket", UnixListener::bind(&new).map(drop));
        refused("remove a directory", fs::remove_dir(inside.join("empty")));
        let other = inside.join("../outside/file");
        refused("read another file", File::open(&other).map(drop));
        let write = File::options().write(true).open(&other);
        refused("write to another file", write.map(drop));
        refused("remove another file", fs::remove_file(&other));
        let new = inside.join("../outside/new");
        refused("create another file", File::create_new(&new).map(drop));
        refused("move the record away", fs::rename(&file, &new));
        refused("replace it with another file", fs::rename(&other, &file));
        fs::remove_file(&file).unwrap();
        other
    });
    assert_eq!(fs::read(thread.join().unwrap()).unwrap(), b"data");
}
