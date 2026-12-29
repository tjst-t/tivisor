//! `tivisor run` with a real tap. `scripts/tap-tests.sh` creates it and runs these tests.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/directory.rs"]
mod directory;
#[path = "common/efi.rs"]
mod efi;
#[path = "common/linux_events.rs"]
mod linux_events;
#[path = "common/net_guest.rs"]
mod net_guest;
#[path = "../src/nic.rs"]
#[expect(dead_code, reason = "only the command uses everything")]
mod nic;
#[path = "common/only_descriptors.rs"]
mod only_descriptors;
#[path = "common/pass.rs"]
mod pass;
#[path = "common/programs.rs"]
mod programs;
#[path = "common/refuse.rs"]
mod refuse;
#[path = "common/remote.rs"]
mod remote;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/uefi.rs"]
mod uefi;
#[path = "common/wait.rs"]
mod wait;

use boot::{has_no_problems, has_no_problems_with_firmware, program_output};
use net_guest::{SECOND_CLIENT, WORKS};
use tivisor::save::SaveFiles;
use tivisor::virtio::{OffloadLimit, VirtioPci};

const MAC: &str = "52:54:00:01:02:03";
const OTHER_MAC: &str = "52:54:00:01:02:04";

/// How long the guest may need to boot or to exchange its data. Most of the waits end much
/// earlier. This one only keeps a defect from blocking the script.
const TIMEOUT: Duration = Duration::from_secs(600);

/// A new directory, which is deleted at the end.
struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let output = Command::new("mktemp").arg("-d").output().unwrap();
        assert!(output.status.success());
        Self(String::from_utf8(output.stdout).unwrap().trim_end().into())
    }

    fn write(&self, name: &str, content: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, content).unwrap();
        path
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The program, which ends with the test.
struct Program(Child);

impl Program {
    fn wait(&mut self) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(start.elapsed() < TIMEOUT, "the program does not end");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run(directory: &Directory, nics: &[String]) -> Program {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
    command.args(["run", "--cpus=2", "--memory-mib=256"]);
    start(directory, command, nics)
}

/// Adds the rest of the arguments. The files get the output.
fn start(directory: &Directory, mut command: Command, nics: &[String]) -> Program {
    let kernel = directory.write("kernel", &boot::kernel());
    let initramfs = directory.write("initramfs", &net_guest::initramfs());
    command.arg("--kernel").arg(kernel);
    command.arg("--initramfs").arg(initramfs);
    command.arg("--cmdline");
    command.arg(net_guest::command_line(SECOND_CLIENT));
    start_without_kernel(directory, command, nics)
}

/// The values with options are for descriptors.
fn start_without_kernel(directory: &Directory, mut command: Command, nics: &[String]) -> Program {
    for nic in nics {
        let name = match nic.starts_with("mac=") {
            true => "--nic-with",
            false => "--nic",
        };
        command.arg(name).arg(nic);
    }
    command.stdout(File::create(directory.0.join("output")).unwrap());
    command.stderr(File::create(directory.0.join("messages")).unwrap());
    Program(command.spawn().unwrap())
}

/// The driver divides nothing, and calculates no checksums. The host does that for its own
/// data neither, so all offloads are in use in both directions.
#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn linux_exchanges_data_with_the_host_tap() {
    exchange_data(false);
}

/// The process cannot open anything, also not the taps, and Linux restarts the VM.
#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn linux_exchanges_data_with_a_received_host_tap() {
    exchange_data(true);
}

fn exchange_data(with_descriptors: bool) {
    /// Two for each boot.
    const CONNECTIONS: usize = 6;
    let directory = Directory::new();
    let read = |name| {
        let content = fs::read(directory.0.join(name)).unwrap();
        String::from_utf8_lossy(&content).into_owned()
    };
    let listener = TcpListener::bind("10.0.0.1:5000").expect("use scripts/tap-tests.sh");
    listener.set_nonblocking(true).unwrap();
    // The guest uses the last one. The other one is here because all must have one limit.
    let mut program = if with_descriptors {
        let taps = ["tap1", "tap0"].map(open);
        let image = File::open(directory.write("image", &boot::kernel())).unwrap();
        let initramfs = directory.write("ramdisk", &net_guest::initramfs());
        let initramfs = File::open(initramfs).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        command.args(["run", "--cpus=2", "--memory-mib=256"]);
        command.args(["--kernel=/dev/fd/970", "--initramfs=/dev/fd/971"]);
        command.arg("--cmdline");
        command.arg(net_guest::command_line(SECOND_CLIENT));
        for (file, number) in [(&image, 970), (&initramfs, 971)] {
            pass::pass(&mut command, file, number);
        }
        for (tap, number) in taps.iter().zip(972..) {
            assert_eq!(flags(tap) & libc::O_NONBLOCK, 0);
            pass::pass(&mut command, tap, number);
        }
        only_descriptors::restrict(&mut command);
        let nics = [received(972, OTHER_MAC), received(973, MAC)];
        start_without_kernel(&directory, command, &nics)
    } else {
        let nics = [format!("tap1,{OTHER_MAC}"), format!("tap0,{MAC}")];
        run(&directory, &nics)
    };
    for connection in 0..CONNECTIONS {
        let stream = accept(&listener, || {
            let ended = program.0.try_wait().unwrap();
            assert!(
                ended.is_none(),
                "connection {connection}, {ended:?}:\n{}\n{}",
                read("messages"),
                read("output")
            );
        });
        let result = net_guest::exchange(&stream);
        assert!(result.is_ok(), "{result:?}:\n{}", read("output"));
    }
    // SAFETY: the call has no memory operand, and nobody has waited for the process yet.
    unsafe { libc::kill(program.0.id() as libc::pid_t, libc::SIGTERM) };
    let status = program.wait();
    assert_eq!(status.code(), Some(143), "{}", read("messages"));
    let output = read("output");
    has_no_problems(&output);
    // The last one may not have been printed.
    let works = program_output(&output).matches(WORKS).count();
    assert!(works >= CONNECTIONS - 1, "{output}");
}

/// The value of `--nic-with`.
fn received(number: i32, mac: &str) -> String {
    format!("mac={mac},mtu=1500,fd={number}")
}

fn flags(file: &File) -> libc::c_int {
    // SAFETY: the call has no memory operand.
    unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) }
}

/// Waits for the guest. `check` fails if it has ended.
#[track_caller]
fn accept(listener: &TcpListener, mut check: impl FnMut()) -> TcpStream {
    let start = Instant::now();
    let stream = loop {
        match listener.accept() {
            Ok((stream, address)) => {
                assert_eq!(address.ip().to_string(), "10.0.0.2");
                break stream;
            }
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::WouldBlock, "{e}"),
        }
        check();
        assert!(start.elapsed() < TIMEOUT, "there is no connection");
        std::thread::sleep(Duration::from_millis(1));
    };
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(TIMEOUT)).unwrap();
    stream
}

/// A connection survives that the guest is saved in the middle of it, and continues in
/// `tivisor restore`.
#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn a_connection_survives_a_restore_host_tap() {
    let directory = Directory::new();
    let read = |name| {
        let content = fs::read(directory.0.join(name)).unwrap();
        String::from_utf8_lossy(&content).into_owned()
    };
    let listener = TcpListener::bind("10.0.0.1:5000").expect("use scripts/tap-tests.sh");
    listener.set_nonblocking(true).unwrap();
    let limit = OffloadLimit::new();
    let nic = nic::NicArgument::parse(&format!("tap0,{MAC}")).unwrap();
    let nic = nic.open(&[], limit, false).unwrap();
    // The places are those of `tivisor run`.
    let add_devices = Box::new(move |vm: &_, root: &mut tivisor::pci::PciRoot, _: &mut _| {
        root.add(1, VirtioPci::rng(vm)?)?;
        root.add(31, VirtioPci::nic(vm, &nic)?)?;
        Ok(())
    });
    let guest = net_guest::Guest::start(SECOND_CLIENT, add_devices);
    let mut stream = accept(&listener, || {
        assert!(guest.is_running(), "{}", guest.text())
    });
    // The guest is sending now, and nobody takes most of it.
    let mut first = vec![0; 100_000];
    stream.read_exact(&mut first).unwrap();
    let saved = directory.0.join("saved");
    fs::create_dir(&saved).unwrap();
    let files = ["state", "ram"].map(|name| File::create(saved.join(name)).unwrap());
    guest.save(&SaveFiles {
        state: &files[0],
        ram: &files[1],
    });

    // As for a VM with firmware, which this one is not.
    let without_kernel = |nics: &[String]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        command.arg("restore").arg(&saved);
        start_without_kernel(&directory, command, nics)
    };
    let restore = |nics: &[String]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        command.arg("restore").arg(&saved);
        start(&directory, command, nics)
    };
    // The first VM has set all of this. Now it gets values that no device uses, so that every change
    // shows.
    let used = Settings {
        header: 12,
        checksum: true,
        segments: true,
    };
    assert_eq!(settings("tap0"), used);
    let unused = Settings {
        header: 16,
        checksum: false,
        segments: false,
    };
    {
        let tap = open("tap0");
        // SAFETY: the kernel only reads the number, and the other call has no memory operand.
        let results = unsafe {
            [
                libc::ioctl(
                    tap.as_raw_fd(),
                    libc::TUNSETVNETHDRSZ,
                    &raw const unused.header,
                ),
                libc::ioctl(tap.as_raw_fd(), libc::TUNSETOFFLOAD, 0),
            ]
        };
        assert_eq!(results, [0; 2], "{}", io::Error::last_os_error());
    }
    assert_eq!(settings("tap0"), unused);
    for (nics, expected) in [
        (&[format!("tap0,{OTHER_MAC}")][..], "slot 31"),
        (
            &[],
            "but the arguments have 0 disks and 0 network interfaces",
        ),
    ] {
        assert_eq!(restore(nics).wait().code(), Some(1));
        let messages = read("messages");
        assert!(messages.contains(expected), "{messages}");
        assert!(messages.contains("has changed nothing"), "{messages}");
        // Another VM could use the tap.
        assert_eq!(settings("tap0"), unused, "{messages}");
    }
    let nics = [format!("tap0,{MAC}")];
    assert_eq!(without_kernel(&nics).wait().code(), Some(1));
    let messages = read("messages");
    assert!(messages.contains("was started with a kernel"), "{messages}");
    assert!(messages.contains("has changed nothing"), "{messages}");
    assert_eq!(settings("tap0"), unused, "{messages}");
    // The same with a descriptor that this process keeps. The next attempt can use it too.
    let tap = open("tap0");
    let restore_received = |mac: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        command.arg("restore").arg(&saved);
        pass::pass(&mut command, &tap, 970);
        start(&directory, command, &[received(970, mac)])
    };
    for (nic, expected) in [
        (received(970, OTHER_MAC), "the MAC address"),
        (
            format!("mac={MAC},mtu=1400,fd=970"),
            "set mtu= in --nic-with",
        ),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        command.arg("restore").arg(&saved);
        pass::pass(&mut command, &tap, 970);
        assert_eq!(start(&directory, command, &[nic]).wait().code(), Some(1));
        let messages = read("messages");
        assert!(messages.contains(expected), "{messages}");
        assert!(messages.contains("has changed nothing"), "{messages}");
        assert_eq!(settings_of(&tap, "tap0"), unused, "{messages}");
        // This belongs to the open file, and not to the tap.
        assert_ne!(flags(&tap) & libc::O_NONBLOCK, 0);
    }
    let mut program = restore_received(MAC);
    let result = net_guest::exchange(Rest(&first, &stream));
    assert!(
        result.is_ok(),
        "{result:?}:\n{}\n{}",
        read("messages"),
        read("output")
    );
    // The driver starts again, and then the VM.
    for _ in 0..3 {
        let stream = accept(&listener, || {
            let ended = program.0.try_wait().unwrap();
            assert!(ended.is_none(), "{ended:?}:\n{}", read("messages"));
        });
        let result = net_guest::exchange(&stream);
        assert!(result.is_ok(), "{result:?}:\n{}", read("output"));
    }
    // SAFETY: the call has no memory operand, and nobody has waited for the process yet.
    unsafe { libc::kill(program.0.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(program.wait().code(), Some(143), "{}", read("messages"));
    has_no_problems(&read("output"));
}

/// The other side of a guest, which exchanges data with it in one connection after another.
#[derive(Default)]
struct Server {
    ends: AtomicBool,
    /// The one that is open now.
    connection: Mutex<Option<TcpStream>>,
    /// Those that were right.
    count: AtomicU32,
}

impl Server {
    /// Works until `ends`. Fails if the guest gets or sends something wrong.
    fn run(&self, listener: &TcpListener) {
        while !self.ends.load(Ordering::SeqCst) {
            let stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(e) => {
                    assert_eq!(e.kind(), io::ErrorKind::WouldBlock, "{e}");
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
            };
            stream.set_nonblocking(false).unwrap();
            // Longer than a save and a restore can take. If the guest stands still, the test ends
            // this earlier.
            let limit = Duration::from_secs(900);
            stream.set_read_timeout(Some(limit)).unwrap();
            stream.set_write_timeout(Some(limit)).unwrap();
            *self.connection.lock().unwrap() = Some(stream.try_clone().unwrap());
            // `End` sets this first, so either this sees it, or `End` sees the connection.
            if self.ends.load(Ordering::SeqCst) {
                return;
            }
            let result = net_guest::exchange(&stream);
            *self.connection.lock().unwrap() = None;
            // At the end of the test, the guest is gone.
            if self.ends.load(Ordering::SeqCst) {
                return;
            }
            result.unwrap();
            self.count.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn is_connected(&self) -> bool {
        self.connection.lock().unwrap().is_some()
    }

    fn count(&self) -> u32 {
        self.count.load(Ordering::SeqCst)
    }
}

/// Ends the server when it is dropped, also if the test fails.
struct End<'a>(&'a Server);

impl Drop for End<'_> {
    fn drop(&mut self) {
        self.0.ends.store(true, Ordering::SeqCst);
        if let Some(connection) = &*self.0.connection.lock().unwrap() {
            let _ = connection.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// The guest exchanges data all the time, while one command after another runs, saves and restores
/// it (T9). Each VM gets a copy of the disk that was made after the save. Most saves wait for no
/// certain moment, so the saves come during the boot, a new start of the driver and a restart too.
///
/// `TIVISOR_STRESS_MOVES` is the number of the moves. The first one can be from an older version, see
/// `common/programs.rs`.
fn move_often(with_firmware: bool) {
    let moves = std::env::var("TIVISOR_STRESS_MOVES").map_or(10, |n| n.parse().unwrap());
    let listener = TcpListener::bind("10.0.0.1:5000").expect("use scripts/tap-tests.sh");
    listener.set_nonblocking(true).unwrap();
    // The directory for temporary files can be on a file system without direct I/O.
    let directory = directory::Directory::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")));
    let sockets = directory::Directory::for_sockets();
    let socket = sockets.0.join("api");
    let place = |name: &str| directory.0.join(name);
    let read = |name| String::from_utf8_lossy(&fs::read(place(name)).unwrap()).into_owned();
    let (kernel, initramfs) = (boot::kernel(), net_guest::initramfs());
    // The device for random numbers has the number 0, and then the disk comes.
    let line = net_guest::command_line(if with_firmware {
        "-- c2"
    } else {
        SECOND_CLIENT
    });
    if with_firmware {
        fs::write(place("firmware"), uefi::firmware()).unwrap();
        efi::create_linux_disk(&place("disk-0"), &kernel, &initramfs, &line);
    } else {
        fs::write(place("kernel"), kernel).unwrap();
        fs::write(place("initramfs"), initramfs).unwrap();
    }
    let start = |number: u32| {
        let mut command = Command::new(programs::of_move(number));
        if number == 0 {
            command.args(["run", "--cpus=2", "--memory-mib=256"]);
        } else {
            command
                .arg("restore")
                .arg(place(&format!("saved-{number}")));
        }
        if with_firmware {
            if number == 0 {
                command.arg("--firmware").arg(place("firmware"));
            }
            command.arg("--disk").arg(place(&format!("disk-{number}")));
        } else {
            command.arg("--kernel").arg(place("kernel"));
            command.arg("--initramfs").arg(place("initramfs"));
            command.arg("--cmdline").arg(&line);
        }
        command.arg(format!("--nic=tap0,{MAC}"));
        command.arg("--api").arg(&socket);
        command.stdout(File::create(place("output")).unwrap());
        command.stderr(File::create(place("messages")).unwrap());
        Program(command.spawn().unwrap())
    };
    let check_output = |output: &str| {
        assert!(!output.contains("Kernel panic"), "{output}");
        if with_firmware {
            has_no_problems_with_firmware(output);
        } else {
            has_no_problems(output);
        }
    };
    let server = Server::default();
    let (moves, during) = std::thread::scope(|scope| {
        let thread = scope.spawn(|| server.run(&listener));
        let _end = End(&server);
        let check = |program: &mut Program| {
            let ended = program.0.try_wait().unwrap();
            let texts = || format!("{}\n{}", read("messages"), read("output"));
            assert!(ended.is_none(), "{ended:?}:\n{}", texts());
            assert!(!thread.is_finished(), "{}", texts());
        };
        let mut program = start(0);
        let begin = Instant::now();
        while !server.is_connected() {
            check(&mut program);
            assert!(begin.elapsed() < TIMEOUT, "{}", read("output"));
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut during = 0;
        let mut number = 0;
        // On a slow host, more of the saves come while the guest starts. The test then goes on.
        while number < moves || 4 * during < number && number < 5 * moves {
            number += 1;
            // Not a multiple of the time that an exchange takes.
            std::thread::sleep(Duration::from_millis(u64::from(number) * 37 % 500));
            check(&mut program);
            during += u32::from(server.is_connected());
            let saved = place(&format!("saved-{number}"));
            let mut save = Command::new(programs::of_move(number - 1));
            save.arg("save").arg("--api").arg(&socket).arg(&saved);
            // A slow host is no reason to fail.
            save.args(["--terminate", "--timeout-seconds=600"]);
            let result = save.output().unwrap();
            let text = String::from_utf8_lossy(&result.stderr);
            assert_eq!(
                result.status.code(),
                Some(0),
                "{text}\n{}",
                read("messages")
            );
            assert_eq!(program.wait().code(), Some(0), "{}", read("messages"));
            check_output(&read("output"));
            if with_firmware {
                let [old, new] = [number - 1, number].map(|n| place(&format!("disk-{n}")));
                let copy = Command::new("cp")
                    .arg("--sparse=always")
                    .args([&old, &new])
                    .status();
                assert!(copy.unwrap().success());
                fs::remove_file(old).unwrap();
            }
            program = start(number);
            let begin = Instant::now();
            while !read("messages").contains("restored the saved VM") {
                check(&mut program);
                assert!(begin.elapsed() < TIMEOUT, "{}", read("messages"));
                std::thread::sleep(Duration::from_millis(1));
            }
            fs::remove_dir_all(saved).unwrap();
            // The next restore can repair what this one has done wrong, so sometimes it has to wait.
            if number % 3 == 0 {
                let before = server.count();
                let begin = Instant::now();
                while server.count() == before {
                    check(&mut program);
                    assert!(begin.elapsed() < 4 * TIMEOUT, "{}", read("output"));
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
        // The guest still works: the first of these can have begun before the last save.
        let before = server.count();
        let begin = Instant::now();
        while server.count() < before + 3 {
            check(&mut program);
            assert!(begin.elapsed() < TIMEOUT, "{}", read("output"));
            std::thread::sleep(Duration::from_millis(1));
        }
        // The guest prints this after it has compared the data. It ends if there was a difference, and
        // the server would not notice that. The first can have been the one of the VM before.
        while program_output(&read("output")).matches(WORKS).count() < 2 {
            check(&mut program);
            assert!(begin.elapsed() < TIMEOUT, "{}", read("output"));
            std::thread::sleep(Duration::from_millis(1));
        }
        check_output(&read("output"));
        (number, during)
    });
    let count = server.count();
    println!("firmware: {with_firmware}, {moves} moves, {during} during one of {count} exchanges");
    let [old, new] = [0, 1].map(programs::describe);
    println!("saved by {old}, continued by {new}");
    assert!(4 * during >= moves, "{during}");
}

#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn data_goes_on_after_each_move_host_tap() {
    move_often(false);
}

#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn data_goes_on_after_each_move_with_firmware_host_tap() {
    move_often(true);
}

/// What a VM changes in a tap. The tap keeps it when nobody has it open.
#[derive(Debug, PartialEq, Eq)]
struct Settings {
    /// The length of the header of each frame.
    header: libc::c_int,
    /// The program that has the tap accepts frames without a checksum, and TCP segments that are
    /// still to be divided.
    checksum: bool,
    segments: bool,
}

/// Nobody else may have the tap open.
#[track_caller]
fn settings(name: &str) -> Settings {
    settings_of(&open(name), name)
}

/// `tap` is the open interface with this name.
#[track_caller]
fn settings_of(tap: &File, name: &str) -> Settings {
    let mut header = 0;
    // SAFETY: the kernel only writes the number.
    let result = unsafe { libc::ioctl(tap.as_raw_fd(), libc::TUNGETVNETHDRSZ, &raw mut header) };
    assert_eq!(result, 0, "{}", io::Error::last_os_error());
    // From `linux/ethtool.h`: `ETHTOOL_GTXCSUM` and `ETHTOOL_GTSO`. They change nothing.
    let [checksum, segments] = [0x16, 0x1e].map(|command: u32| {
        /// `struct ethtool_value`.
        #[repr(C)]
        struct Value {
            command: u32,
            data: u32,
        }
        let mut value = Value { command, data: 2 };
        let mut request = request(name);
        request.ifr_ifru.ifru_data = (&raw mut value).cast();
        let socket = UnixDatagram::unbound().unwrap();
        // SAFETY: the kernel uses only the two structures.
        let result =
            unsafe { libc::ioctl(socket.as_raw_fd(), libc::SIOCETHTOOL, &raw mut request) };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
        assert!(value.data < 2);
        value.data == 1
    });
    Settings {
        header,
        checksum,
        segments,
    }
}

/// Opens an existing tap, which changes none of its settings.
#[track_caller]
fn open(name: &str) -> File {
    open_with(name, libc::IFF_TAP | libc::IFF_NO_PI | libc::IFF_VNET_HDR)
}

#[track_caller]
fn open_with(name: &str, flags: libc::c_int) -> File {
    let tap = File::options().read(true).write(true).open("/dev/net/tun");
    let tap = tap.unwrap();
    let mut request = request(name);
    request.ifr_ifru.ifru_flags = flags as libc::c_short;
    // SAFETY: the kernel uses only the structure.
    let result = unsafe { libc::ioctl(tap.as_raw_fd(), libc::TUNSETIFF, &raw mut request) };
    assert_eq!(result, 0, "{}", io::Error::last_os_error());
    tap
}

fn request(name: &str) -> libc::ifreq {
    // SAFETY: all bytes of this structure can be zero.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    for (to, from) in request.ifr_name.iter_mut().zip(name.bytes()) {
        *to = from as libc::c_char;
    }
    request
}

/// A connection whose first bytes were read already.
struct Rest<'a>(&'a [u8], &'a TcpStream);

impl Read for Rest<'_> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        match self.0.is_empty() {
            false => self.0.read(data),
            true => self.1.read(data),
        }
    }
}

impl Write for Rest<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.1.write(data)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.1.flush()
    }
}

/// Two devices cannot have the same tap, and what is missing is not created.
#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn a_tap_that_cannot_be_used_is_an_error_host_tap() {
    for (names, expected) in [
        (&["tap0", "tap0"][..], "it is given twice"),
        (&["missing"], "hint: create it"),
        (&["bridge0"], "it is not a tap interface"),
        (&["tun0"], "it is not a tap interface"),
        (&["others"], "hint: it must belong to the user"),
    ] {
        let directory = Directory::new();
        let nics: Vec<_> = names.iter().map(|name| format!("{name},{MAC}")).collect();
        let status = run(&directory, &nics).wait();
        let messages = fs::read_to_string(directory.0.join("messages")).unwrap();
        assert_eq!(status.code(), Some(1), "{names:?}: {messages}");
        assert!(messages.contains(expected), "{names:?}: {messages}");
    }
}

/// A mistake of whoever has opened the tap has a reason that tells it.
#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn a_received_file_that_is_no_usable_host_tap_is_an_error() {
    let tap = open("tap0");
    let copy = tap.try_clone().unwrap();
    let no_interface = File::options().read(true).write(true).open("/dev/net/tun");
    let no_interface = no_interface.unwrap();
    let without_header = open_with("tap1", libc::IFF_TAP | libc::IFF_NO_PI);
    let tun = open_with("tun0", libc::IFF_TUN | libc::IFF_NO_PI);
    let null = File::open("/dev/null").unwrap();
    let mut only_name = File::options();
    let only_name = only_name.read(true).custom_flags(libc::O_PATH);
    let only_name = only_name.open("/dev/net/tun").unwrap();
    let other = open("tap2");
    // Starts a VM that has two network interfaces if `second` is there.
    let start_with = |first: &File, second: Option<&File>, knows_call: bool| {
        let directory = Directory::new();
        let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        command.args(["run", "--cpus=1", "--memory-mib=256"]);
        let mut nics = vec![received(970, MAC)];
        pass::pass(&mut command, first, 970);
        if let Some(second) = second {
            nics.push(received(971, OTHER_MAC));
            pass::pass(&mut command, second, 971);
        }
        if !knows_call {
            refuse::refuse(&mut command, libc::SYS_kcmp, None);
        }
        let mut program = start(&directory, command, &nics);
        let read = || fs::read_to_string(directory.0.join("messages")).unwrap();
        let output = || fs::read(directory.0.join("output")).unwrap();
        let start = Instant::now();
        // Until the guest runs, or the start has failed.
        while output().is_empty() {
            if let Some(status) = program.0.try_wait().unwrap() {
                return (status.code(), read());
            }
            assert!(start.elapsed() < TIMEOUT);
            std::thread::sleep(Duration::from_millis(10));
        }
        (None, read())
    };
    for (first, second, expected) in [
        (&null, None, "it is not a tap interface"),
        (&tun, None, "it is not a tap interface"),
        (&only_name, None, "only names a file (O_PATH)"),
        (&no_interface, None, "the tap has no interface"),
        (&without_header, None, "IFF_VNET_HDR is missing"),
        (&tap, Some(&copy), "fd=971: it is the same tap as fd=970"),
    ] {
        let before = flags(first);
        let (code, messages) = start_with(first, second, true);
        assert_eq!(code, Some(1), "{expected}: {messages}");
        assert!(messages.contains("cannot use the network interface fd="));
        assert!(messages.contains(expected), "{expected}: {messages}");
        if second.is_none() {
            assert_eq!(flags(first), before, "{expected}");
        }
    }
    let warning = "warning: cannot find out whether two network interfaces have the same tap";
    for (second, knows_call, is_warned) in [
        (Some(&other), true, false),
        (Some(&other), false, true),
        (None, false, false),
    ] {
        let (code, messages) = start_with(&tap, second, knows_call);
        assert_eq!(code, None, "{messages}");
        assert_eq!(messages.contains(warning), is_warned, "{messages}");
    }
}

/// Not a test, but a measurement of the network interface, which takes about eight minutes. It does
/// nothing unless there is a file `.tmp/measure-nic`, which it removes. The file is empty, or has the
/// CPUs for all threads, such as `18-26`. The programs that `scripts/measure-io.py` names have to be
/// built before. The results are added to `.tmp/measure-nic.jsonl`.
#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn measure_the_speed_host_tap() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let request = root.join(".tmp/measure-nic");
    let Ok(cpus) = fs::read_to_string(&request) else {
        println!("NOT MEASURED: there is no file {request:?}");
        return;
    };
    fs::remove_file(&request).unwrap();
    let mut command = Command::new(root.join("scripts/measure-io.py"));
    command.arg("nic").arg("--output");
    command.arg(root.join(".tmp/measure-nic.jsonl"));
    if !cpus.trim().is_empty() {
        command.arg("--cpus").arg(cpus.trim());
    }
    assert!(command.status().unwrap().success());
}
