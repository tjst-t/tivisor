//! `tivisor run` with a real tap. `scripts/tap-tests.sh` creates it and runs these tests.

use std::fs::{self, File};
use std::io;
use std::net::TcpListener;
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
#[path = "common/remote.rs"]
mod remote;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/wait.rs"]
mod wait;
use boot::{has_no_problems, program_output};
use net_guest::{SECOND_CLIENT, WORKS};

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
    let kernel = directory.write("kernel", &boot::kernel());
    let initramfs = directory.write("initramfs", &net_guest::initramfs());
    let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
    command.arg("run").arg("--kernel").arg(kernel);
    command.arg("--initramfs").arg(initramfs);
    command.args(["--cpus=2", "--memory-mib=256", "--cmdline"]);
    command.arg(net_guest::command_line(SECOND_CLIENT));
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
        let start = Instant::now();
        let stream = loop {
            match listener.accept() {
                Ok((stream, address)) => {
                    assert_eq!(address.ip().to_string(), "10.0.0.2");
                    break stream;
                }
                Err(e) => assert_eq!(e.kind(), io::ErrorKind::WouldBlock, "{e}"),
            }
            let ended = program.0.try_wait().unwrap();
            assert!(
                ended.is_none() && start.elapsed() < TIMEOUT,
                "connection {connection}, {ended:?}:\n{}\n{}",
                read("messages"),
                read("output")
            );
            std::thread::sleep(Duration::from_millis(1));
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(TIMEOUT)).unwrap();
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
