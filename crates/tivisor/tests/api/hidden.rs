//! The commands for a running VM have the same user as the VMM, but not its restrictions. So another
//! process of this user may not get anything through them (9 in docs/spec/05-isolation/02-design.md).

use super::*;
use std::os::fd::FromRawFd;
use std::os::unix::fs::MetadataExt;
use std::ptr;

const COMMANDS: [&[&str]; 9] = [
    &["status"],
    &["events"],
    &["pause"],
    &["resume"],
    &["power-button"],
    &["reset"],
    &["terminate"],
    &["save", "saved"],
    &["console"],
];

/// Both ends of a new terminal.
fn terminal() -> (File, File) {
    let (mut window, mut tty) = (0, 0);
    let null = ptr::null_mut();
    // SAFETY: the pointers are valid or may be null. Both descriptors are new and have no other owner.
    unsafe {
        let result = libc::openpty(&mut window, &mut tty, null, ptr::null(), ptr::null());
        assert_eq!(result, 0);
        for fd in [window, tty] {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        (File::from_raw_fd(window), File::from_raw_fd(tty))
    }
}

/// A process that ends together with this value.
struct Started(Child);

impl Drop for Started {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// What this process gets to know through `/proc` about another one of the same user.
fn accessible(process: u32) -> Vec<&'static str> {
    let place = PathBuf::from(format!("/proc/{process}"));
    let mut names = Vec::new();
    for name in ["root", "cwd", "exe"] {
        // Through the link, as an attacker would.
        if fs::metadata(place.join(name)).is_ok() {
            names.push(name);
        }
    }
    if fs::read_dir(place.join("fd")).is_ok() {
        names.push("fd");
    }
    for name in ["mem", "maps", "environ"] {
        if File::open(place.join(name)).is_ok() {
            names.push(name);
        }
    }
    names
}

/// Waits until the command has connected.
fn wait_for_connection(
    listener: &UnixListener,
    process: &mut Child,
    window: &mut File,
) -> UnixStream {
    let start = Instant::now();
    loop {
        match listener.accept() {
            Ok((client, _)) => return client,
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::WouldBlock),
        }
        let status = process.try_wait().unwrap();
        if status.is_some() || start.elapsed() > Duration::from_secs(30) {
            // SAFETY: the call has no memory operand.
            unsafe { libc::fcntl(window.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
            let mut output = [0; 4096];
            let length = window.read(&mut output).unwrap_or(0);
            let output = String::from_utf8_lossy(&output[..length]);
            panic!("no connection, {status:?}: {output}");
        }
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn no_process_of_the_same_user_can_use_the_files_of_a_command() {
    // SAFETY: the call has no operand.
    if unsafe { libc::geteuid() } == 0 {
        println!("NOT TESTED, root can use the files of every process");
        return;
    }
    let directory = Directory::for_sockets();
    let listener = UnixListener::bind(directory.socket()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let (mut window, tty) = terminal();
    let mut all = vec!["root", "cwd", "exe", "fd", "mem", "maps", "environ"];
    // From 2 on, Yama refuses the memory of every process. Without Yama there is no such file.
    let scope = fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope").unwrap_or_default();
    if scope.trim().parse().is_ok_and(|scope: u32| scope >= 2) {
        all.retain(|name| *name != "mem");
    }
    // This shows that the test would find something.
    let sleep = Started(Command::new("sleep").arg("600").spawn().unwrap());
    let other = sleep.0.id();
    let start = Instant::now();
    while accessible(other) != all {
        // It has another file until its `exec`, or none of this can be used on this host.
        let found = accessible(other);
        assert!(start.elapsed() < Duration::from_secs(10), "{found:?}");
        thread::sleep(Duration::from_millis(1));
    }

    for arguments in COMMANDS {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        command.args(arguments).arg("--api").arg(directory.socket());
        command.current_dir(&directory.0);
        command.stdin(tty.try_clone().unwrap());
        command.stdout(tty.try_clone().unwrap());
        command.stderr(tty.try_clone().unwrap());
        // `console` needs the terminal.
        let prepare = || {
            // SAFETY: the calls have no memory operand.
            match unsafe { libc::setsid() != -1 && libc::ioctl(0, libc::TIOCSCTTY, 1) == 0 } {
                true => Ok(()),
                false => Err(io::Error::last_os_error()),
            }
        };
        // SAFETY: the calls are allowed between `fork` and `exec`.
        unsafe { command.pre_exec(prepare) };
        let mut process = Started(command.spawn().unwrap());
        // It waits for a reply, which never comes.
        let _client = wait_for_connection(&listener, &mut process.0, &mut window);
        let process = process.0.id();
        // The files of such a process belong to root.
        let owner = fs::metadata(format!("/proc/{process}/fd")).unwrap().uid();
        assert_eq!(owner, 0, "{arguments:?}");
        assert_eq!(accessible(process), [""; 0], "{arguments:?}");
    }
}

/// Lets the kernel refuse `PR_SET_DUMPABLE`.
fn refuse_protection(command: &mut Command) {
    let instruction = |code: u32, jf, k| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf,
        k,
    };
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let equal = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let ret = libc::BPF_RET | libc::BPF_K;
    let program = [
        instruction(load, 0, 0),
        instruction(equal, 3, libc::SYS_prctl as u32),
        // The first argument.
        instruction(load, 0, 16),
        instruction(equal, 1, libc::PR_SET_DUMPABLE as u32),
        instruction(ret, 0, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32),
        instruction(ret, 0, libc::SECCOMP_RET_ALLOW),
    ];
    let prctl = |option, value: libc::c_ulong, pointer: *const libc::sock_fprog| {
        // SAFETY: the pointer is null or valid, and the kernel only reads.
        match unsafe { libc::prctl(option, value, pointer, 0_u64, 0_u64) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    };
    // SAFETY: the function only makes two system calls, which are allowed after a fork.
    unsafe {
        command.pre_exec(move || {
            let program = libc::sock_fprog {
                len: program.len() as u16,
                filter: program.as_ptr().cast_mut(),
            };
            prctl(libc::PR_SET_NO_NEW_PRIVS, 1, ptr::null())?;
            prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER.into(),
                &program,
            )
        })
    };
}

/// The user can still control the VM.
#[test]
fn a_command_that_cannot_be_hidden_only_gives_a_warning() {
    let directory = Directory::for_sockets();
    let (_window, tty) = terminal();
    for arguments in COMMANDS {
        // There is no VM, so all of them fail in the same way as always.
        let run = |is_refused: bool| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
            command.args(arguments).arg("--api").arg(directory.socket());
            command.current_dir(&directory.0);
            command.stdin(tty.try_clone().unwrap());
            if is_refused {
                refuse_protection(&mut command);
            }
            let output = command.output().unwrap();
            let errors = String::from_utf8(output.stderr).unwrap();
            (output.status.code(), output.stdout, errors)
        };
        let (expected, refused) = (run(false), run(true));
        assert!(!expected.2.contains("warning"), "{}", expected.2);
        let (warning, rest) = refused.2.split_once('\n').unwrap();
        let begin =
            "tivisor: warning: cannot protect the memory of the process: Operation not permitted";
        assert!(warning.starts_with(begin), "{warning}");
        assert_eq!(
            (refused.0, refused.1, rest),
            (expected.0, expected.1, &*expected.2)
        );
    }
}
