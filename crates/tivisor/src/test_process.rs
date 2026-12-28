//! Runs a test in a process of its own, because it changes the whole process or ends it.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// The value for the test in the other process. Without it, the test has to do nothing.
pub const VARIABLE: &str = "TIVISOR_TEST_PROCESS";
/// Longer than everything on a busy host.
pub const TIMEOUT: Duration = Duration::from_secs(300);

/// A process that is killed if the test fails.
pub struct Process(pub Child);

impl Process {
    /// Starts this program with only one of its ignored tests.
    ///
    /// SIGINT, SIGTERM and the signal of the API are blocked, because the test is not on the first
    /// thread, and that one must not receive them.
    pub fn start(test: &str, value: &OsStr, stdout: Stdio, stderr: Stdio) -> Self {
        Self::start_with(test, value, stdout, stderr, false)
    }

    /// As `start`. The user can ask for backtraces.
    pub fn start_with(
        test: &str,
        value: &OsStr,
        stdout: Stdio,
        stderr: Stdio,
        backtrace: bool,
    ) -> Self {
        // The program does this itself, but the tests have threads before they can do it.
        let arenas = "1".as_ref();
        Self::start_with_arenas(test, value, stdout, stderr, backtrace, arenas)
    }

    /// As `start_with`, but with another value of `MALLOC_ARENA_MAX`.
    pub fn start_with_arenas(
        test: &str,
        value: &OsStr,
        stdout: Stdio,
        stderr: Stdio,
        backtrace: bool,
        arenas: &OsStr,
    ) -> Self {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            // Otherwise the tests keep what the standard library writes.
            .args(["--ignored", "--exact", "--nocapture", "--test-threads=1"])
            .arg(test)
            .env(VARIABLE, value)
            .env_remove("RUST_LIB_BACKTRACE")
            .env("MALLOC_ARENA_MAX", arenas)
            .env_remove("GLIBC_TUNABLES")
            .env("RUST_BACKTRACE", if backtrace { "1" } else { "0" })
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr);
        let block_signals = || {
            // SAFETY: the set is initialized before it is used, and the signals are valid.
            unsafe {
                let mut signals = std::mem::zeroed();
                libc::sigemptyset(&raw mut signals);
                libc::sigaddset(&raw mut signals, libc::SIGINT);
                libc::sigaddset(&raw mut signals, libc::SIGTERM);
                libc::sigaddset(&raw mut signals, tivisor::api::END_SIGNAL);
                libc::pthread_sigmask(libc::SIG_BLOCK, &raw const signals, std::ptr::null_mut());
            }
            Ok(())
        };
        // SAFETY: all of these functions may be called between `fork` and `exec`.
        unsafe { command.pre_exec(block_signals) };
        Self(command.spawn().unwrap())
    }

    pub fn wait(&mut self) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(start.elapsed() < TIMEOUT, "the process does not end");
            thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A pipe that has no room. Whoever writes to it has to wait.
pub fn full_pipe() -> (io::PipeReader, io::PipeWriter) {
    let (reader, writer) = io::pipe().unwrap();
    fill(&writer);
    (reader, writer)
}

/// Writes to the pipe until it has no room. Another process can have it already, because this does
/// not change the flags that all copies of a descriptor share.
pub fn fill(pipe: &io::PipeWriter) {
    let mut again = File::options();
    again.write(true).custom_flags(libc::O_NONBLOCK);
    let again = again.open(format!("/proc/self/fd/{}", pipe.as_raw_fd()));
    let mut again = again.unwrap();
    let error = loop {
        if let Err(error) = again.write(b"x") {
            break error;
        }
    };
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
}

/// Reads until all writers are gone.
pub fn read(mut from: impl Read + Send + 'static) -> JoinHandle<String> {
    thread::spawn(move || {
        let mut data = Vec::new();
        from.read_to_end(&mut data).unwrap();
        String::from_utf8_lossy(&data).into_owned()
    })
}
