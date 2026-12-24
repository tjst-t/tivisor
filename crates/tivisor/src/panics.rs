//! Messages about panics, which are errors of TiVisor. A panic on a thread of a vCPU or of a
//! device does not end the process at once.
//!
//! The standard library writes them to the standard error itself. If nobody reads that, the
//! thread would wait there, and the VM would not end.

use std::any::Any;
use std::backtrace::{Backtrace, BacktraceStatus};
use std::collections::HashMap;
use std::panic;
use std::sync::{Mutex, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use crate::output::Output;

/// How long a thread that panics waits until its message is written. The process can end just
/// after that, for example if the panic is on the main thread or cannot unwind.
const TIMEOUT: Duration = Duration::from_secs(1);
/// The guest may be able to repeat a panic of a device by resetting the device. Those of one
/// place in the source are reported at most this often.
const INTERVAL: Duration = Duration::from_secs(60);

/// Lets all threads report panics as messages.
pub fn report_to(messages: Output) {
    let reports = Reports::default();
    panic::set_hook(Box::new(move |info| {
        let place = info.location().map(ToString::to_string).unwrap_or_default();
        if !reports.may_report(&place, Instant::now()) {
            return;
        }
        let thread = thread::current();
        let name = thread.name().unwrap_or("without a name");
        let mut text = describe(name, &place, info.payload());
        // Only if the user has asked for it with the variables of the standard library.
        let backtrace = Backtrace::capture();
        if backtrace.status() == BacktraceStatus::Captured {
            text.push_str(&format!("\n{backtrace}"));
        }
        messages.message_of_panic(&text, TIMEOUT);
    }));
}

fn describe(thread: &str, place: &str, payload: &dyn Any) -> String {
    let what = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown reason");
    format!("error in TiVisor: thread '{thread}' panicked at {place}:\n{what}")
}

/// When each place in the source last had a report.
#[derive(Default)]
struct Reports(Mutex<HashMap<String, Instant>>);

impl Reports {
    /// Whether a panic at this place may be reported now. Never waits: if another thread
    /// panics at the same moment, both may.
    fn may_report(&self, place: &str, now: Instant) -> bool {
        let mut last = match self.0.try_lock() {
            Ok(last) => last,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return true,
        };
        let is_recent = |last: &Instant| now.saturating_duration_since(*last) < INTERVAL;
        if last.get(place).is_some_and(is_recent) {
            return false;
        }
        last.insert(place.to_owned(), now);
        true
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read, Write};
    use std::os::fd::AsRawFd;
    use std::process::{Child, Command, Stdio};

    use super::*;
    use crate::output::{Format, Line};

    /// Tells the process below that it may change the hook and end itself.
    const MARKER: &str = "TIVISOR_TEST_PANICS";
    /// Longer than everything on a busy host.
    const LIMIT: Duration = Duration::from_secs(120);

    #[test]
    fn panics_of_one_place_are_reported_once_a_minute() {
        let reports = Reports::default();
        let start = Instant::now();
        assert!(reports.may_report("a:1", start));
        assert!(reports.may_report("b:1", start));
        for ms in [0, 1, 59_999] {
            assert!(!reports.may_report("a:1", start + Duration::from_millis(ms)));
        }
        assert!(reports.may_report("a:1", start + INTERVAL));
        assert!(!reports.may_report("a:1", start + INTERVAL * 3 / 2));
        // Another thread is in the same function. A panic must not wait for it.
        let _held = reports.0.lock().unwrap();
        assert!(reports.may_report("a:1", start));
    }

    #[test]
    fn the_message_contains_every_usual_kind_of_payload() {
        for payload in [&"why" as &dyn Any, &"why".to_string()] {
            assert_eq!(
                describe("vcpu-1", "a.rs:2:3", payload),
                "error in TiVisor: thread 'vcpu-1' panicked at a.rs:2:3:\nwhy"
            );
        }
        assert!(describe("a", "b", &1).ends_with("unknown reason"));
    }

    /// What the test below runs in a process of its own, because all threads share the hook.
    #[test]
    #[ignore = "another test runs this"]
    fn panicking_process() {
        // Not together with other tests.
        if std::env::var_os(MARKER).is_none() {
            return;
        }
        let stderr = io::stderr();
        let stream = std::os::fd::AsFd::as_fd(&stderr).try_clone_to_owned();
        let stream = std::fs::File::from(stream.unwrap());
        let messages = Output::new(stream, Format::Raw, Line::default(), None).unwrap();
        report_to(messages.clone());
        for name in ["one", "two"] {
            let thread = thread::Builder::new().name(name.into());
            let thread = thread.spawn(|| {
                for _ in 0..1000 {
                    let result = panic::catch_unwind(|| panic!("expected"));
                    assert!(result.is_err());
                }
                panic!("the last\none of {:?}", thread::current().name());
            });
            assert!(thread.unwrap().join().is_err());
        }
        // Nobody waits any more.
        std::process::exit(0);
    }

    struct Process(Child);

    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    impl Process {
        fn start(stderr: Stdio) -> Self {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--ignored", "--exact", "panics::tests::panicking_process"])
                // Otherwise the tests keep what the standard library writes.
                .arg("--nocapture")
                .env(MARKER, "")
                .env_remove("RUST_BACKTRACE")
                .env_remove("RUST_LIB_BACKTRACE")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(stderr);
            Self(command.spawn().unwrap())
        }

        fn wait(&mut self) {
            let start = Instant::now();
            while self.0.try_wait().unwrap().is_none() {
                assert!(start.elapsed() < LIMIT, "a panic waits for a reader");
                thread::sleep(Duration::from_millis(1));
            }
            assert!(self.0.wait().unwrap().success());
        }
    }

    #[test]
    fn a_panic_does_not_wait_for_whoever_reads_the_messages() {
        let (_reader, writer) = io::pipe().unwrap();
        let set_flags = |flags: libc::c_int| {
            // SAFETY: the call has no memory operand.
            let result = unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_SETFL, flags) };
            assert_eq!(result, 0);
        };
        set_flags(libc::O_NONBLOCK);
        while (&writer).write(b"x").is_ok() {}
        set_flags(0);
        Process::start(writer.into()).wait();
    }

    #[test]
    fn panics_are_messages() {
        let (mut reader, writer) = io::pipe().unwrap();
        let mut process = Process::start(writer.into());
        let reading = thread::spawn(move || {
            let mut text = String::new();
            reader.read_to_string(&mut text).map(|_| text)
        });
        process.wait();
        let text = reading.join().unwrap().unwrap();
        for line in text.lines() {
            assert!(line.starts_with("tivisor: "), "{text}");
        }
        for (part, count) in [
            ("expected", 1),
            ("error in TiVisor: thread 'one' panicked at ", 2),
            ("tivisor: the last\ntivisor: one of Some(\"one\")\n", 1),
            // The places are the same.
            ("thread 'two'", 0),
        ] {
            assert_eq!(text.matches(part).count(), count, "{part} in {text}");
        }
    }
}
