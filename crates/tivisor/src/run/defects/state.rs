//! What the management API tells while the process ends. The process of these tests is a patient
//! one, so nothing ends before it was seen.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::{UnixListener, UnixStream};

use tivisor::api::client::{self, Format};

use super::boot::restart_on_button;
use super::directory::Directory;
use super::power_off::{Files, PROCESS, send, wait_for};
use super::*;

/// Adds a socket for the API to the files.
pub(super) fn add_socket(files: &Files) -> (Directory, PathBuf) {
    let directory = Directory::for_sockets();
    let socket = directory.0.join("api");
    files.add("api", socket.as_os_str().as_bytes());
    (directory, socket)
}

/// Makes a named pipe.
pub(super) fn make_pipe(path: &Path) {
    let name = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: the name is a valid string.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
}

/// Fails if nobody reads the pipe in time, instead of waiting for that without an end. It has to be
/// less than a pipe can hold.
#[track_caller]
pub(super) fn write_to_reader(pipe: &Path, data: &[u8]) {
    let mut writer = None;
    wait_until("the reader", || {
        let mut options = fs::File::options();
        options.write(true).custom_flags(libc::O_NONBLOCK);
        writer = options.open(pipe).ok();
        writer.is_some()
    });
    writer.unwrap().write_all(data).unwrap();
}

/// Asks again if the host is too busy to answer the client in its time, until `timeout` is over.
fn status(socket: &Path, timeout: Duration) -> Result<String, client::ClientError> {
    let start = Instant::now();
    loop {
        match client::status(socket, Format::Json) {
            Err(e) if e.to_string().ends_with("timed out") && start.elapsed() < timeout => {}
            result => return result,
        }
    }
}

/// The client needs 10 seconds to give up.
#[test]
fn a_process_that_never_answers_fails_the_test() {
    let directory = Directory::for_sockets();
    let socket = directory.0.join("api");
    let _listener = UnixListener::bind(&socket).unwrap();
    let error = status(&socket, Duration::ZERO).unwrap_err().to_string();
    assert!(error.ends_with("timed out"), "{error}");
}

#[track_caller]
fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < TIMEOUT, "{what}");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn the_status_tells_that_the_guest_was_asked_to_turn_its_power_off() {
    let files = Files::new("shutting-down", &restart_on_button());
    let (_directory, socket) = add_socket(&files);
    let (mut process, lines, errors) = files.start();
    let status = || status(&socket, TIMEOUT).unwrap_or_else(|e| panic!("{e}"));
    wait_for(&lines, "ready");
    assert!(!status().contains("shutting_down"));
    send(&process, libc::SIGTERM);
    wait_until("the guest is asked", || {
        status().contains(r#""state":"running","activity":"shutting_down""#)
    });
    send(&process, libc::SIGINT);
    let code = process.wait().code();
    assert_eq!(code, Some(143), "{}", errors.join().unwrap());
}

/// Nobody reads the messages, so the process waits at its end.
#[test]
fn the_status_tells_why_there_is_no_vm() {
    let files = Files::new("no-vm", b"");
    let (_directory, socket) = add_socket(&files);
    // The process reads the kernel when the test has its connection.
    files.replace("kernel", make_pipe);
    let kernel = files.0.join("kernel");
    let (_errors, full) = full_pipe();
    let _process = Process::start(PROCESS, files.0.as_os_str(), Stdio::null(), full.into());

    let mut client = None;
    wait_until("the socket", || {
        client = UnixStream::connect(&socket).ok();
        client.is_some()
    });
    let client = client.unwrap();
    client.set_read_timeout(Some(TIMEOUT)).unwrap();
    let mut client = BufReader::new(client);
    let mut status = move || {
        let request = b"{\"method\":\"io.github.tjst-t.tivisor.vm0.GetStatus\"}\0";
        client.get_mut().write_all(request).unwrap();
        let mut reply = Vec::new();
        client.read_until(0, &mut reply).unwrap();
        String::from_utf8(reply).unwrap()
    };
    let first = status();
    assert!(first.contains(r#""state":"creating""#), "{first}");
    // The message has an advice, which is on a line of its own.
    write_to_reader(&kernel, &[b'x'; 4096]);
    let mut last = String::new();
    wait_until("the VM has ended", || {
        last = status();
        last.contains(r#""state":"ended","pause_reasons""#)
    });
    let (_, error) = last.split_once(r#""error":""#).expect(&last);
    assert!(!error.contains("hint") && !error.contains(r"\n"), "{last}");
}
