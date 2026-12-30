//! Nothing opens a file after the first VM is begun (D-42).

use std::ffi::OsStr;

use super::directory::Directory;
use super::power_off::{Files, send, try_wait_for};
use super::*;

/// The test below that is the process.
const PROCESS: &str = "run::defects::no_files::process_without_files";
/// The file with the path of a socket for the management API, if there shall be one.
const API: &str = "api";

/// Lets the kernel end the process when this thread, or one that it creates, opens a file. The
/// others have a list of system calls already, and only get an error.
pub(super) fn forbid() {
    const CALLS: [libc::c_long; 6] = [
        libc::SYS_open,
        libc::SYS_creat,
        libc::SYS_openat,
        libc::SYS_openat2,
        libc::SYS_open_by_handle_at,
        libc::SYS_open_tree,
    ];
    const LOAD: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    const EQUAL: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    const RETURN: u32 = libc::BPF_RET | libc::BPF_K;
    let instruction = |code: u32, jf, k| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf,
        k,
    };
    // The number of the call is at the start.
    let mut program = vec![instruction(LOAD, 0, 0)];
    for call in CALLS {
        program.push(instruction(EQUAL, 1, call as u32));
        program.push(instruction(RETURN, 0, libc::SECCOMP_RET_KILL_PROCESS));
    }
    program.push(instruction(RETURN, 0, libc::SECCOMP_RET_ALLOW));
    let program = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_mut_ptr(),
    };
    // SAFETY: the kernel only reads the program, which has the given length.
    let result = unsafe {
        assert_eq!(
            libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1_u64, 0_u64, 0_u64, 0_u64),
            0
        );
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0,
            &program,
        )
    };
    assert_eq!(result, 0, "{}", io::Error::last_os_error());
}

#[test]
#[ignore = "another test runs this"]
fn process_without_files() {
    let Some(directory) = std::env::var_os(VARIABLE).map(PathBuf::from) else {
        return;
    };
    // As in `main`.
    crate::preparation::limit_arenas();
    FORBIDS_FILES.store(true, Ordering::SeqCst);
    let has = |name| directory.join(name).exists();
    let arguments = Arguments {
        api: fs::read_to_string(directory.join(API))
            .ok()
            .map(socket::Arguments::at),
        paused: false,
        // Whoever ends the VM does not have to wait for the guest.
        disks: vec![DiskArgument::new(
            directory.join("disk"),
            DiskKind::ReadOnly,
        )],
        nics: Vec::new(),
        boot: if has("firmware") {
            Boot::Firmware {
                info: InfoSource::NextToImage(directory.join("firmware.info")),
                image: directory.join("firmware"),
            }
        } else {
            Boot::Kernel {
                kernel: directory.join("kernel"),
                initramfs: has("initramfs").then(|| directory.join("initramfs")),
                command_line: "console=ttyS0 panic=-1".into(),
            }
        },
        source: new_vm(4, 256 << 20),
        // This also looks for the available memory.
        allocation: RamAllocation::Prepared,
        isolation: true,
        ownership: None,
        variables: None,
        failure_timeout: Duration::ZERO,
        shutdown_timeout: SHUTDOWN_TIMEOUT,
        write_errors: WriteErrors::Report,
    };
    process::exit(exit_code_of(arguments).into());
}

/// The filter works, or the other tests here would mean nothing.
#[test]
fn a_process_that_opens_a_file_is_ended() {
    let name = "run::defects::no_files::process_that_opens_a_file";
    for new in ["", "new"] {
        let mut process = Process::start(name, OsStr::new(new), Stdio::null(), Stdio::null());
        let signal = std::os::unix::process::ExitStatusExt::signal(&process.wait());
        assert_eq!(signal, Some(libc::SIGSYS), "{new}");
    }
}

#[test]
#[ignore = "another test runs this"]
fn process_that_opens_a_file() {
    let Some(new) = std::env::var_os(VARIABLE) else {
        return;
    };
    forbid();
    let open = || fs::File::open("/dev/null").map(drop);
    let _ = if new.is_empty() {
        open()
    } else {
        thread::spawn(open).join().unwrap()
    };
}

/// Linux uses all vCPUs and the disk, and restarts.
#[test]
fn a_vm_opens_no_files_even_if_it_restarts() {
    const RESTARTS: usize = 3;
    for api in [false, true] {
        let files = Files::new("no-files", &boot::kernel());
        files.add("initramfs", &boot::reboot_initramfs());
        let directory = Directory::for_sockets();
        let socket = directory.0.join("api");
        if api {
            files.add(API, socket.as_os_str().as_bytes());
        }
        let (mut process, lines, errors) = files.start_test(PROCESS, false);
        for _ in 0..=RESTARTS {
            if let Err(e) = try_wait_for(&lines, "TiVisor: ready.") {
                drop(process);
                panic!("{e}: {}", errors.join().unwrap());
            }
        }
        send(&process, libc::SIGTERM);
        let status = process.wait();
        let errors = errors.join().unwrap();
        assert_eq!(status.code(), Some(143), "{status}: {errors}");
        // The second one is about the page map, whose file was opened before.
        for message in ["error:", "warning: cannot check"] {
            assert!(!errors.contains(message), "{errors}");
        }
        assert!(!socket.exists());
    }
}

/// The same with firmware, which starts a program from the disk. That one writes a variable, and
/// restarts.
#[test]
fn a_vm_with_firmware_opens_no_files_even_if_it_restarts() {
    let files = Files::new("no-files-firmware", b"");
    let image = concat!(env!("CARGO_MANIFEST_DIR"), "/../../.tmp/firmware/OVMF.fd");
    let image = fs::read(image).expect("run scripts/build-firmware.sh first");
    files.add("firmware", &image);
    files.replace("disk", |path| {
        efi::create_disk(path, &efi::variable_writer(), &[]);
    });
    let (mut process, lines, errors) = files.start_test(PROCESS, false);
    for _ in 0..3 {
        if let Err(e) = try_wait_for(&lines, efi::WRITTEN.trim()) {
            drop(process);
            panic!("{e}: {}", errors.join().unwrap());
        }
    }
    send(&process, libc::SIGTERM);
    let status = process.wait();
    let errors = errors.join().unwrap();
    assert_eq!(status.code(), Some(143), "{status}: {errors}");
    assert!(!errors.contains("error:"), "{errors}");
}

/// The C library ignores the first of these and then calculates a number from a file. The others
/// mean something else for it than for this program.
#[test]
fn a_strange_number_of_arenas_opens_no_files() {
    for arenas in ["08", " 8", "0X8", "-1", "x"] {
        let files = Files::new("no-files-arenas", &boot::kernel());
        files.add("initramfs", &boot::reboot_initramfs());
        let (process, lines, errors) = files.start_test_with_arenas(PROCESS, false, arenas);
        // Once more after a restart.
        for _ in 0..2 {
            if let Err(e) = try_wait_for(&lines, "TiVisor: ready.") {
                drop(process);
                panic!("{arenas:?}: {e}: {}", errors.join().unwrap());
            }
        }
        send(&process, libc::SIGTERM);
        let mut process = process;
        let status = process.wait();
        let errors = errors.join().unwrap();
        assert_eq!(status.code(), Some(143), "{arenas:?}: {status}: {errors}");
    }
}

/// The names of the functions were looked up before the VM.
#[test]
fn a_backtrace_opens_no_files() {
    let files = Files::new("no-files-panic", &boot::bzimage(panic_vcpu()));
    let (mut process, _lines, errors) = files.start_test(PROCESS, true);
    let status = process.wait();
    let errors = errors.join().unwrap();
    assert_eq!(status.code(), Some(3), "{status}: {errors}");
    let begin = "tivisor: backtrace of thread 'vcpu-0' at ";
    let (_, backtrace) = errors.split_once(begin).expect(&errors);
    // Functions of this program and the standard library.
    for name in ["Defects", "std::thread"] {
        assert!(backtrace.contains(name), "{errors}");
    }
}
