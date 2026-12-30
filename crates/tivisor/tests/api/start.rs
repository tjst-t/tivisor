//! The arguments for the start that need the API: `--paused`, `--api-fd` and `--api-user`.

use std::net::{TcpListener, UdpSocket};
use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd};

use super::*;
use pass::pass;

/// The number that the tests use, which nothing else has in these small processes.
const NUMBER: RawFd = 100;

/// `tivisor run` with a socket that the test keeps.
fn start_with_socket(listener: &UnixListener, socket: &Path, kernel: &Path, more: &[&str]) -> Vmm {
    let mut command = Vmm::command(&["--api-fd=100".as_ref()], kernel);
    command.args(more);
    pass(&mut command, listener, NUMBER);
    Vmm::start_command(command, socket)
}

fn vm_request(method: &str, parameters: &str) -> Vec<u8> {
    format!("{{\"method\":\"{VM}.{method}\",\"parameters\":{{{parameters}}}}}\0").into()
}

/// The name of the process.
#[track_caller]
fn instance(socket: &Path) -> String {
    let mut client = connect(socket).unwrap();
    let reply = call(&mut client, &request(&format!("{VM}.GetCapabilities"))).unwrap();
    let (_, rest) = reply.split_once(r#""instance":""#).unwrap();
    rest.split_once('"').unwrap().0.into()
}

const NEEDS_INSTANCE: &str =
    r#"{"error":"org.varlink.service.InvalidParameter","parameters":{"parameter":"instance"}}"#;

#[test]
fn a_paused_vm_does_nothing_until_it_is_resumed() {
    let files = Directory::for_sockets();
    let (socket, kernel) = (files.socket(), files.kernel(tick()));
    let arguments = ["--paused".as_ref(), "--api".as_ref(), &*socket];
    let mut vmm = Vmm::start_with(&arguments, &socket, &kernel);
    vmm.first_connection();
    vmm.wait_until("the VM is paused", |vmm| {
        vmm.status(&["--json"]).contains(r#""state":"paused""#)
    });
    let status = vmm.status(&["--json"]);
    assert_contains(
        &status,
        &[r#""state":"paused","pause_reasons":["operator"],"boot":0,"#],
    );
    // A reset does not end the pause.
    assert_eq!(client("reset", &socket, &[]).0, Some(0));
    let next = r#""state":"paused","pause_reasons":["operator"],"boot":1,"#;
    vmm.wait_until("the next VM", |vmm| vmm.status(&["--json"]).contains(next));
    // The guest would print without an end.
    thread::sleep(Duration::from_millis(300));
    assert_eq!(vmm.printed.load(Ordering::Relaxed), 0);
    let resumed = client("resume", &socket, &[]);
    assert_eq!(resumed, (Some(0), String::new(), String::new()));
    vmm.wait_for_guest();
    assert_eq!(client("terminate", &socket, &[]).0, Some(0));
    assert_eq!(vmm.wait().code(), Some(0));
    // Only the first VM waits because of the start. Whoever has reset it knows that it is paused.
    let errors = vmm.errors();
    let count = errors.matches("the VM waits for tivisor resume").count();
    assert_eq!(count, 1, "{errors}");
}

/// Reads the messages until the one that says that the VM waits. The VM must be ready for the operator
/// from that moment on, so nothing here takes longer than needed.
#[track_caller]
fn wait_until_told(vmm: &mut Vmm) {
    let mut text = Vec::new();
    let errors = vmm.process.stderr.as_mut().unwrap();
    let mut byte = [0];
    while !text.ends_with(b"the VM waits for tivisor resume before its guest runs\n") {
        let length = errors.read(&mut byte).unwrap();
        assert_eq!(length, 1, "{}", String::from_utf8_lossy(&text));
        text.push(byte[0]);
    }
}

/// Whoever sees the message can use the commands at once (#399). `TIVISOR_PAUSED_STARTS` is how often
/// this is tried.
#[test]
fn a_vm_that_says_that_it_waits_can_be_used_at_once() {
    let count = std::env::var("TIVISOR_PAUSED_STARTS");
    let count = count.map_or(10, |count| count.parse().unwrap());
    let files = Directory::for_sockets();
    let kernel = files.kernel(tick());
    let saved = files.0.join("saved");
    let save = |socket: &Path| client("save", socket, &[saved.to_str().unwrap()]);
    let success = (Some(0), String::new(), String::new());
    for i in 0..count {
        for (is_saved, is_restored) in [(true, false), (false, true), (false, false)] {
            let name = format!("{i}: {is_saved} {is_restored}");
            // Each has a socket of its own, because the old one can still be there for a moment.
            let socket = files.0.join(format!("api-{i}-{is_saved}-{is_restored}"));
            let arguments = ["--paused".as_ref(), "--api".as_ref(), &*socket];
            let command = if is_restored {
                let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
                command.arg("restore").arg(&saved).arg("--kernel");
                command.arg(&kernel).args(arguments);
                command
            } else {
                Vmm::command(&arguments, &kernel)
            };
            let mut vmm = Vmm::start_command(command, &socket);
            // Before the message, so that the first request is as early as possible.
            let mut early = vmm.first_connection();
            wait_until_told(&mut vmm);
            let status = call(&mut early, &request(&format!("{VM}.GetStatus"))).unwrap();
            let state = match is_restored {
                true => r#""state":"prepared""#,
                false => r#""state":"paused""#,
            };
            assert!(status.contains(state), "{name}: {status}");
            if is_saved {
                let (code, _, errors) = save(&socket);
                assert_eq!(code, Some(0), "{name}: {errors}");
            }
            assert_eq!(client("resume", &socket, &[]), success, "{name}");
            vmm.wait_for_guest();
            assert_eq!(client("terminate", &socket, &[]).0, Some(0), "{name}");
            assert_eq!(vmm.wait().code(), Some(0), "{name}: {}", vmm.errors());
        }
        fs::remove_dir_all(&saved).unwrap();
    }
}

/// Both processes use the same socket, one after the other.
#[test]
fn a_request_for_the_last_process_does_not_end_the_next_vm() {
    let files = Directory::for_sockets();
    let (socket, kernel) = (files.socket(), files.kernel(tick()));
    let listener = UnixListener::bind(&socket).unwrap();
    let mut vmm = start_with_socket(&listener, &socket, &kernel, &[]);
    vmm.wait_for_guest();
    let last = instance(&socket);
    assert_eq!(client("terminate", &socket, &[]).0, Some(0));
    assert_eq!(vmm.wait().code(), Some(0), "{}", vmm.errors());
    // It belongs to whoever has started the process.
    assert!(socket.exists());

    // They wait for the next process, also if their client has gone.
    let old = format!(r#""instance":"{last}""#);
    let mut waiting: Vec<_> = ["", &old]
        .iter()
        .map(|parameters| {
            let mut client = connect(&socket).unwrap();
            client
                .write_all(&vm_request("Terminate", parameters))
                .unwrap();
            client
        })
        .collect();
    let mut gone = connect(&socket).unwrap();
    gone.write_all(&vm_request("Terminate", "")).unwrap();
    drop(gone);
    // Nobody gets an error for this one.
    let mut silent = connect(&socket).unwrap();
    let request = format!("{{\"method\":\"{VM}.Terminate\",\"oneway\":true}}\0");
    silent.write_all(request.as_bytes()).unwrap();
    drop(silent);
    let mut vmm = start_with_socket(&listener, &socket, &kernel, &[]);
    vmm.wait_for_guest();
    assert_eq!(receive(&mut waiting[0]).unwrap(), NEEDS_INSTANCE);
    assert_contains(
        &receive(&mut waiting[1]).unwrap(),
        &[&format!("{VM}.OtherInstance")],
    );
    let now = instance(&socket);
    assert_ne!(now, last);

    // Everything that means one process needs its name, and the rest does not.
    let more = r#","recent_bytes":0,"take_over":false"#;
    for (method, parameters) in [
        ("Pause", ""),
        ("Resume", ""),
        ("PressPowerButton", ""),
        ("Reset", ""),
        ("Terminate", ""),
        (
            "Save",
            r#""request_id":"a","state_descriptor":0,"ram_descriptor":1"#,
        ),
        ("CancelJob", r#""id":"job-1""#),
        ("GetJob", r#""id":"job-1""#),
    ] {
        let mut client = connect(&socket).unwrap();
        let reply = call(&mut client, &vm_request(method, parameters)).unwrap();
        assert_eq!(reply, NEEDS_INSTANCE, "{method}");
    }
    let with = |member: &str, parameters: &str| {
        format!(r#"{{"method":"{VM}.{member},"parameters":{{{parameters}}}}}"#) + "\0"
    };
    let mut client = connect(&socket).unwrap();
    let request = with(r#"OpenConsole","upgrade":true"#, &more[1..]);
    assert_eq!(
        call(&mut client, request.as_bytes()).unwrap(),
        NEEDS_INSTANCE
    );
    let subscribe = r#"Subscribe","more":true"#;
    let request = with(subscribe, r#""after":0"#);
    let mut client = connect(&socket).unwrap();
    assert_eq!(
        call(&mut client, request.as_bytes()).unwrap(),
        NEEDS_INSTANCE
    );
    let reply = call(&mut client, with(subscribe, "").as_bytes()).unwrap();
    assert!(reply.starts_with(r#"{"parameters""#), "{reply}");
    let mut client = connect(&socket).unwrap();
    for method in ["GetStatus", "ListJobs"] {
        let reply = call(&mut client, &vm_request(method, "")).unwrap();
        assert!(reply.starts_with(r#"{"parameters""#), "{reply}");
    }
    vmm.wait_for_guest();
    let terminate = vm_request("Terminate", &format!(r#""instance":"{now}""#));
    call(&mut client, &terminate).unwrap();
    assert_eq!(vmm.wait().code(), Some(0));
}

/// The commands always say which process they mean.
#[test]
fn every_command_works_with_an_inherited_socket() {
    let files = Directory::for_sockets();
    let (socket, kernel) = (files.socket(), files.kernel(tick()));
    let listener = UnixListener::bind(&socket).unwrap();
    let mut vmm = start_with_socket(&listener, &socket, &kernel, &["--api-user=54321"]);
    vmm.wait_for_guest();
    // SAFETY: the call has no memory operand.
    let flags = unsafe { libc::fcntl(listener.as_raw_fd(), libc::F_GETFL) };
    // Otherwise the thread for the socket could wait for a client that has gone.
    assert_ne!(flags & libc::O_NONBLOCK, 0);
    for command in ["pause", "resume", "reset", "status"] {
        let (code, _, errors) = client(command, &socket, &[]);
        assert_eq!((code, &*errors), (Some(0), ""), "{command}");
    }
    vmm.wait_for_guest();
    // The guest has not enabled it.
    let (code, _, errors) = client("power-button", &socket, &[]);
    assert_eq!(code, Some(1), "{errors}");
    assert_contains(&errors, &["GuestNotReady"]);
    let saved = files.0.join("saved");
    let (code, _, errors) = client("save", &socket, &[saved.to_str().unwrap()]);
    assert_eq!(code, Some(0), "{errors}");
    assert!(saved.join("state").exists());
    let console = tivisor::api::client::open_console(&socket, None, 0, false);
    assert!(console.is_ok(), "{:?}", console.err());
    drop(console);
    assert_eq!(client("terminate", &socket, &[]).0, Some(0));
    assert_eq!(vmm.wait().code(), Some(0), "{}", vmm.errors());
}

/// A mistake must not end in a VM that nobody can manage.
#[test]
fn only_a_listening_unix_stream_socket_is_accepted() {
    let files = Directory::for_sockets();
    let kernel = files.kernel(tick());
    // SAFETY: the calls have no memory operands, and the results are new descriptors.
    let socket = |kind| unsafe {
        let socket = libc::socket(libc::AF_UNIX, kind | libc::SOCK_CLOEXEC, 0);
        assert!(socket >= 0);
        OwnedFd::from_raw_fd(socket)
    };
    let packets = socket(libc::SOCK_SEQPACKET);
    // It gets an address of its own.
    let address = libc::sa_family_t::try_from(libc::AF_UNIX).unwrap();
    // SAFETY: the address is valid for its size, and the second call has no memory operand.
    unsafe {
        let size = size_of_val(&address) as libc::socklen_t;
        let bound = libc::bind(packets.as_raw_fd(), (&raw const address).cast(), size);
        assert_eq!((bound, libc::listen(packets.as_raw_fd(), 1)), (0, 0));
    }
    let any = "127.0.0.1:0";
    let not_unix = "it is no UNIX stream socket";
    let cases: [(OwnedFd, &str); 6] = [
        (File::open("/dev/null").unwrap().into(), "it is no socket"),
        (TcpListener::bind(any).unwrap().into(), not_unix),
        (UdpSocket::bind(any).unwrap().into(), not_unix),
        (packets, not_unix),
        (
            socket(libc::SOCK_STREAM),
            "the socket does not listen for connections",
        ),
        (
            UnixStream::pair().unwrap().0.into(),
            "the socket does not listen for connections",
        ),
    ];
    let run = |descriptor: Option<&OwnedFd>| {
        let mut command = Vmm::command(&["--api-fd=100".as_ref()], &kernel);
        if let Some(descriptor) = descriptor {
            pass(&mut command, descriptor, NUMBER);
        }
        let output = command.stdin(Stdio::null()).output().unwrap();
        let errors = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{errors}");
        assert!(output.stdout.is_empty());
        errors
    };
    for (descriptor, reason) in &cases {
        let expected = format!("cannot start the VM: cannot use --api-fd 100: {reason}");
        assert_contains(&run(Some(descriptor)), &[&expected]);
    }
    assert_contains(&run(None), &["--api-fd 100: this descriptor is not open"]);
    // The connections get these from the socket. Each request would then have more than descriptors.
    // Without the last one, they could not get descriptors.
    for (option, value, name) in [
        (libc::SO_PASSCRED, 1, "SO_PASSCRED"),
        (libc::SO_PASSSEC, 1, "SO_PASSSEC"),
        // From `asm-generic/socket.h`.
        (76, 1, "SO_PASSPIDFD"),
        (83, 0, "SO_PASSRIGHTS"),
    ] {
        let socket = files.0.join(name);
        let listener = UnixListener::bind(&socket).unwrap();
        let value: libc::c_int = value;
        // SAFETY: the value is valid for its size.
        let result = unsafe {
            libc::setsockopt(
                listener.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                (&raw const value).cast(),
                size_of_val(&value) as libc::socklen_t,
            )
        };
        if result != 0 && name == "SO_PASSRIGHTS" {
            // Before Linux 6.16. The other tests show that such a kernel is no problem.
            assert_eq!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::ENOPROTOOPT)
            );
            continue;
        }
        assert_eq!(result, 0, "{name}");
        let error = match value {
            0 => format!("cannot use --api-fd 100: the option {name} of the socket is off ("),
            _ => format!("cannot use --api-fd 100: the socket has the option {name} ("),
        };
        assert_contains(&run(Some(&listener.into())), &[&error]);
    }
}

/// Only root can become other users, so this needs `TEST_AS_ROOT` of `scripts/test-on-kernel.sh`.
#[test]
fn one_more_user_can_connect() {
    const VMM: u32 = 50_001;
    const OTHER: u32 = 50_002;
    const STRANGER: u32 = 50_003;
    // SAFETY: the call has no memory operand.
    if unsafe { libc::geteuid() } != 0 {
        println!("NOT TESTED, only root can become other users");
        return;
    }
    let files = Directory::for_sockets();
    let (socket, kernel) = (files.socket(), files.kernel(tick()));
    let listener = UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&files.0, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o666)).unwrap();
    fs::set_permissions(&kernel, fs::Permissions::from_mode(0o644)).unwrap();
    let kvm = fs::metadata("/dev/kvm").unwrap();
    fs::set_permissions("/dev/kvm", fs::Permissions::from_mode(0o666)).unwrap();
    let mut command = Vmm::command(&["--api-fd=100".as_ref()], &kernel);
    command.arg(format!("--api-user={OTHER}")).uid(VMM).gid(VMM);
    pass(&mut command, &listener, NUMBER);
    let mut vmm = Vmm::start_command(command, &socket);
    vmm.wait_for_guest();
    let status = |user: u32| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        command.args(["status", "--api"]).arg(&socket);
        command.uid(user).gid(user);
        command.output().unwrap().status.code()
    };
    let codes = [0, VMM, OTHER, STRANGER].map(status);
    fs::set_permissions("/dev/kvm", kvm.permissions()).unwrap();
    // The last one has connected, but gets no reply.
    assert_eq!(codes, [Some(0), Some(0), Some(0), Some(4)]);

    // A user namespace shows this number for everybody whom it does not know. They would all be "the
    // same user".
    const UNKNOWN: u32 = 65_534;
    let mut command = Vmm::command(&["--api-fd=100".as_ref()], &kernel);
    command.uid(UNKNOWN).gid(UNKNOWN);
    pass(&mut command, &listener, NUMBER);
    let output = command.stdin(Stdio::null()).output().unwrap();
    let errors = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{errors}");
    let expected = "cannot use --api-fd 100: this process has the user ID 65534, which is also";
    assert_contains(&errors, &[expected]);
}

/// The physical addresses that this descriptor of `/proc/PID/pagemap` tells for the RAM of the
/// guest: how many pages are there, and how many of them have an address. The kernel decides that
/// with the privileges at the time when somebody opened it.
fn physical_addresses(page_map: BorrowedFd<'_>, process: u32) -> (usize, usize) {
    const PAGE: u64 = 4096;
    let maps = fs::read_to_string(format!("/proc/{process}/maps")).unwrap();
    let (mut present, mut known) = (0, 0);
    for line in maps.lines().filter(|line| line.contains("/memfd:")) {
        let (range, _) = line.split_once(' ').unwrap();
        let (start, end) = range.split_once('-').unwrap();
        let [start, end] = [start, end].map(|n| u64::from_str_radix(n, 16).unwrap());
        let mut entries = vec![0_u64; ((end - start) / PAGE) as usize];
        let len = entries.len() * 8;
        let position = (start / PAGE * 8) as libc::off_t;
        // SAFETY: the kernel writes at most `len` bytes, which is the length of the buffer.
        let read = unsafe {
            libc::pread(
                page_map.as_raw_fd(),
                entries.as_mut_ptr().cast(),
                len,
                position,
            )
        };
        assert_eq!(read, len as isize, "{}", io::Error::last_os_error());
        let entries = entries.iter().filter(|&entry| entry >> 63 != 0);
        present += entries.clone().count();
        known += entries.filter(|&entry| entry << 9 != 0).count();
    }
    (present, known)
}

/// A process that was started as root has no capabilities later, and its file about its pages does
/// not tell where they are in the memory of the host. A normal user has neither from the start, so
/// only root can notice if TiVisor does this in the wrong order (D-41):
///
/// ```text
/// TEST_AS_ROOT=1 TEST_NAME=start::root_keeps_no_privileges scripts/test-on-kernel.sh 6.12
/// ```
#[test]
fn root_keeps_no_privileges() {
    // SAFETY: the call has no memory operand.
    if unsafe { libc::geteuid() } != 0 {
        println!("NOT TESTED, this is only for root");
        return;
    }
    let files = Directory::for_sockets();
    let (socket, kernel) = (files.socket(), files.kernel(tick()));
    let mut vmm = Vmm::start(&socket, &kernel);
    vmm.wait_for_guest();
    let process = vmm.process.id();
    let threads = fs::read_dir(format!("/proc/{process}/task")).unwrap();
    let mut count = 0;
    for thread in threads {
        let status = fs::read_to_string(thread.unwrap().path().join("status")).unwrap();
        for name in ["CapInh", "CapPrm", "CapEff", "CapAmb"] {
            let line = format!("{name}:\t0000000000000000\n");
            assert!(status.contains(&line), "{name}: {status}");
        }
        // The bounding set stays, but this makes it useless.
        assert!(status.contains("NoNewPrivs:\t1\n"), "{status}");
        count += 1;
    }
    assert!(count > 5, "{count}");

    // The root of a container may not open it, or may not see the addresses.
    let (present, known) = match fs::File::open(format!("/proc/{process}/pagemap")) {
        Ok(own) => {
            let (present, known) = physical_addresses(own.as_fd(), process);
            assert!(present > 0);
            (present, known)
        }
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => (0, 0),
        Err(e) => panic!("{e}"),
    };
    if known == 0 {
        println!("NOT TESTED for the physical addresses, this root is not the one of the host");
        return;
    }
    assert_eq!(known, present);

    // The descriptors of TiVisor itself.
    let check = |result: libc::c_long| {
        assert!(result >= 0, "{}", io::Error::last_os_error());
        // SAFETY: the call has just returned this descriptor, so nobody else owns it.
        unsafe { OwnedFd::from_raw_fd(result as RawFd) }
    };
    // SAFETY: the call has no memory operand.
    let handle = check(unsafe { libc::syscall(libc::SYS_pidfd_open, process, 0) });
    let mut found = 0;
    for file in fs::read_dir(format!("/proc/{process}/fd")).unwrap() {
        let path = file.unwrap().path();
        // One can be closed at this moment.
        let target = fs::read_link(&path).unwrap_or_default();
        if !target.ends_with("pagemap") {
            continue;
        }
        let number: RawFd = path.file_name().unwrap().to_str().unwrap().parse().unwrap();
        // SAFETY: the call has no memory operand.
        let result = unsafe { libc::syscall(libc::SYS_pidfd_getfd, handle.as_raw_fd(), number, 0) };
        let (present, known) = physical_addresses(check(result).as_fd(), process);
        assert!(present > 0);
        assert_eq!(known, 0, "of {present} pages");
        found += 1;
    }
    assert_eq!(found, 1);
}
