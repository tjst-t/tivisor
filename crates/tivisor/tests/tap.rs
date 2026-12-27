//! `tivisor run` with a real tap. `scripts/tap-tests.sh` creates it and runs these tests.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/linux_events.rs"]
mod linux_events;
#[path = "common/net_guest.rs"]
mod net_guest;
#[path = "../src/nic.rs"]
mod nic;
#[path = "common/remote.rs"]
mod remote;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/wait.rs"]
mod wait;

use boot::{has_no_problems, program_output};
use net_guest::{SECOND_CLIENT, WORKS};
use tivisor::save::SaveFiles;
use tivisor::virtio::{DeviceThread, OffloadLimit, VirtioPci};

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

fn start_without_kernel(directory: &Directory, mut command: Command, nics: &[String]) -> Program {
    for nic in nics {
        command.arg("--nic").arg(nic);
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
    /// Two for each boot.
    const CONNECTIONS: usize = 6;
    let directory = Directory::new();
    let read = |name| {
        let content = fs::read(directory.0.join(name)).unwrap();
        String::from_utf8_lossy(&content).into_owned()
    };
    let listener = TcpListener::bind("10.0.0.1:5000").expect("use scripts/tap-tests.sh");
    listener.set_nonblocking(true).unwrap();
    let mut program = run(
        &directory,
        // The guest uses the last one. The other one is here because all must have one limit.
        &[format!("tap1,{OTHER_MAC}"), format!("tap0,{MAC}")],
    );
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
    let nic = nic.open(limit, false).unwrap();
    // The places are those of `tivisor run`.
    let add_devices = Box::new(move |vm: &_, root: &mut tivisor::pci::PciRoot, _: &mut _| {
        let thread = DeviceThread::with_nics(std::slice::from_ref(&nic))?;
        root.add(1, VirtioPci::rng(vm, &thread)?)?;
        root.add(31, VirtioPci::nic(vm, &thread, &nic)?)?;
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
    let mut program = restore(&nics);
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
    let tap = open(name);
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
    let tap = File::options().read(true).write(true).open("/dev/net/tun");
    let tap = tap.unwrap();
    let mut request = request(name);
    let flags = libc::IFF_TAP | libc::IFF_NO_PI | libc::IFF_VNET_HDR;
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
