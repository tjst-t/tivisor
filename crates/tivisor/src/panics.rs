//! Messages about panics, which are errors of TiVisor. A panic on a thread of a vCPU or of a
//! device does not end the process at once.
//!
//! The standard library writes them to the standard error itself. If nobody reads that, the
//! thread would wait there, and the VM would not end.

use std::any::Any;
use std::backtrace::{Backtrace, BacktraceStatus};
use std::cell::Cell;
use std::collections::HashMap;
use std::io;
use std::panic::{self, PanicHookInfo};
use std::process;
use std::sync::{Mutex, MutexGuard, TryLockError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use tivisor::on_panic;
use tivisor::seccomp::{self, Allowed, Starting};

use crate::output::Output;

/// How long the process waits for the message if it ends just after the panic, and how long a
/// thread waits for the lock of the messages.
const TIMEOUT: Duration = Duration::from_secs(1);
/// How long the process waits at its end until it knows the names of the functions in the
/// backtraces. That does not depend on anybody else, but takes long on a busy host.
pub const BACKTRACE_TIMEOUT: Duration = Duration::from_secs(10);
/// The guest may be able to repeat a panic of a device by resetting the device. Those of one
/// place in the source are reported at most this often.
const INTERVAL: Duration = Duration::from_secs(60);

enum Work {
    /// The first line, and what follows it.
    Report(String, Backtrace),
    Flush(mpsc::Sender<()>),
}

/// The thread that turns backtraces into messages.
///
/// The one that panicked cannot do it. It takes long, and until this thread is done, nobody
/// knows what a panic during the cleanup does. Also, some threads must not open the files with
/// the names.
pub struct Backtraces {
    work: mpsc::Sender<Work>,
    /// Until [`Self::wait_until_ready`].
    thread: Cell<Option<Starting<()>>>,
}

/// The system calls of the thread `backtraces`.
fn allowed() -> Allowed {
    Allowed::common()
}

impl Backtraces {
    fn new(messages: Output) -> io::Result<Self> {
        let (sender, receiver) = mpsc::channel();
        let thread = seccomp::start("backtraces", allowed(), find_names_early, move || {
            for work in receiver {
                match work {
                    Work::Report(title, backtrace) => {
                        #[cfg(test)]
                        crate::run::defects::before_backtrace();
                        messages.message(&format!("{title}\n{backtrace}"));
                    }
                    Work::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        })?;
        Ok(Self {
            work: sender,
            thread: Cell::new(Some(thread)),
        })
    }

    /// Waits until the thread needs no more files and is restricted. This takes no time unless the
    /// user has asked for backtraces. Without a limit, because the signals can already end the
    /// process.
    pub fn wait_until_ready(&self) -> io::Result<()> {
        self.thread.take().map_or(Ok(()), |t| t.wait().map(drop))
    }

    /// Waits until all backtraces are messages, but not longer than `timeout`.
    pub fn finish(&self, timeout: Duration) {
        finish(&self.work, timeout);
    }
}

/// As [`Backtraces::finish`].
fn finish(work: &mpsc::Sender<Work>, timeout: Duration) {
    let (done, is_done) = mpsc::channel();
    if work.send(Work::Flush(done)).is_ok() {
        let _ = is_done.recv_timeout(timeout);
    }
}

/// Lets the standard library open the files with the names of the functions, if there will be
/// backtraces. It keeps the content for later ones, when the process must not open files any more
/// (D-42).
fn find_names_early() {
    #[cfg(test)]
    crate::run::defects::before_names();
    let backtrace = Backtrace::capture();
    if backtrace.status() == BacktraceStatus::Captured {
        // The names are only looked up for this.
        let _ = backtrace.to_string();
    }
}

/// Lets all threads report panics as messages.
///
/// They do not wait until these are written, because whoever wants to know how the VM ends
/// would have to wait too. If the main thread panics, its caller has to do that.
pub fn report_to(messages: Output) -> io::Result<Backtraces> {
    let reports = Reports::default();
    let backtraces = Backtraces::new(messages.clone())?;
    let for_hook = backtraces.work.clone();
    panic::set_hook(Box::new(move |info| {
        // Before everything else, so that nothing that happens from now on can hide it.
        on_panic::record();
        #[cfg(test)]
        crate::run::defects::in_panic_hook();
        let place = info.location().map(ToString::to_string).unwrap_or_default();
        let ends_process = !can_unwind(info);
        let omitted = match reports.begin(&place, Instant::now()) {
            Some(omitted) => omitted,
            // There is no later one.
            None if ends_process => 0,
            None => return,
        };
        let thread = thread::current();
        let name = thread.name().unwrap_or("without a name");
        let text = describe(name, &place, info.payload(), omitted);
        let fits = messages.message_of_panic(&text, TIMEOUT);
        if fits {
            // Only if the user has asked for it with the variables of the standard library.
            // This can wait while the other thread looks for names.
            let backtrace = Backtrace::capture();
            if backtrace.status() == BacktraceStatus::Captured {
                let title = format!("backtrace of thread '{name}' at {place}:");
                let _ = for_hook.send(Work::Report(title, backtrace));
            }
        }
        if ends_process {
            if fits {
                finish(&for_hook, BACKTRACE_TIMEOUT);
                messages.finish(TIMEOUT);
            }
            // The standard library would do this too, but first write to the standard error
            // itself, without a time limit.
            process::abort();
        }
        if !fits {
            reports.was_lost(&place, omitted);
        }
    }));
    Ok(backtraces)
}

/// Whether the process continues after the panic. It does not if a destructor panics during
/// another panic, for example. The standard library only tells this in its text for debugging.
/// If that changes, `a_panic_that_ends_the_process_does_not_need_a_reader` fails.
fn can_unwind(info: &PanicHookInfo<'_>) -> bool {
    !format!("{info:?}").contains("can_unwind: false")
}

/// `omitted` is the number of panics at this place that no message has told about.
fn describe(thread: &str, place: &str, payload: &dyn Any, omitted: u64) -> String {
    let what = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown reason");
    let mut text = format!("error in TiVisor: thread '{thread}' panicked at {place}:\n{what}");
    if omitted > 0 {
        text.push_str(&format!("\npanics here that were not reported: {omitted}"));
    }
    text
}

/// The panics of one place in the source.
#[derive(Default)]
struct Reported {
    last: Option<Instant>,
    /// How many there were since then.
    omitted: u64,
}

#[derive(Default)]
struct Reports(Mutex<HashMap<String, Reported>>);

impl Reports {
    /// Never waits. The result is `None` if another thread panics at the same moment.
    fn lock(&self) -> Option<MutexGuard<'_, HashMap<String, Reported>>> {
        match self.0.try_lock() {
            Ok(places) => Some(places),
            Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    /// Counts a panic at this place. If it may be reported now, returns how many were not
    /// reported before it. If in doubt, it may.
    fn begin(&self, place: &str, now: Instant) -> Option<u64> {
        let Some(mut places) = self.lock() else {
            return Some(0);
        };
        let place = places.entry(place.to_owned()).or_default();
        let is_recent = |last| now.saturating_duration_since(last) < INTERVAL;
        if place.last.is_some_and(is_recent) {
            place.omitted += 1;
            return None;
        }
        place.last = Some(now);
        Some(std::mem::take(&mut place.omitted))
    }

    /// There was no room for the message for which [`Self::begin`] returned `omitted`. The next
    /// one may therefore be reported at once.
    fn was_lost(&self, place: &str, omitted: u64) {
        if let Some(mut places) = self.lock() {
            let place = places.entry(place.to_owned()).or_default();
            place.last = None;
            place.omitted += omitted + 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read};
    use std::os::fd::AsFd;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Stdio;

    use super::*;
    use crate::output::{Format, Line};
    use crate::test_process::{Process, VARIABLE, full_pipe, read};

    #[test]
    fn the_list_is_known() {
        crate::lists::check("backtraces", &allowed(), &[]);
    }

    #[test]
    fn panics_of_one_place_are_reported_once_a_minute() {
        let reports = Reports::default();
        let start = Instant::now();
        assert_eq!(reports.begin("a:1", start), Some(0));
        assert_eq!(reports.begin("b:1", start), Some(0));
        for ms in [0, 1, 59_999] {
            let now = start + Duration::from_millis(ms);
            assert_eq!(reports.begin("a:1", now), None);
        }
        assert_eq!(reports.begin("a:1", start + INTERVAL), Some(3));
        assert_eq!(reports.begin("a:1", start + INTERVAL * 3 / 2), None);
        assert_eq!(reports.begin("a:1", start + INTERVAL * 2), Some(1));
        assert_eq!(reports.begin("b:1", start + INTERVAL), Some(0));
        // Another thread is in the same function. A panic must not wait for it.
        let _held = reports.0.lock().unwrap();
        assert_eq!(reports.begin("a:1", start), Some(0));
        reports.was_lost("a:1", 0);
    }

    /// There was no room for the message, so the next panic is reported and tells about it.
    #[test]
    fn a_lost_message_does_not_count_as_a_report() {
        let reports = Reports::default();
        let start = Instant::now();
        assert_eq!(reports.begin("a:1", start), Some(0));
        assert_eq!(reports.begin("a:1", start), None);
        assert_eq!(reports.begin("a:1", start + INTERVAL), Some(1));
        reports.was_lost("a:1", 1);
        assert_eq!(reports.begin("a:1", start + INTERVAL), Some(2));
        assert_eq!(reports.begin("a:1", start + INTERVAL), None);
    }

    #[test]
    fn the_message_contains_every_usual_kind_of_payload() {
        for payload in [&"why" as &dyn Any, &"why".to_string()] {
            let text = "error in TiVisor: thread 'vcpu-1' panicked at a.rs:2:3:\nwhy";
            assert_eq!(describe("vcpu-1", "a.rs:2:3", payload, 0), text);
            assert_eq!(
                describe("vcpu-1", "a.rs:2:3", payload, 7),
                format!("{text}\npanics here that were not reported: 7")
            );
        }
        assert!(describe("a", "b", &1, 0).ends_with("unknown reason"));
    }

    fn report_to_stderr() -> Output {
        let stream = io::stderr().as_fd().try_clone_to_owned().unwrap();
        let stream = std::fs::File::from(stream);
        let messages = Output::new(stream, Format::Raw, Line::default(), None).unwrap();
        report_to(messages.clone()).unwrap();
        messages
    }

    /// What the tests below run in a process of its own, because all threads share the hook.
    #[test]
    #[ignore = "another test runs this"]
    fn panicking_process() {
        let Some(waits) = std::env::var_os(VARIABLE) else {
            return;
        };
        let messages = report_to_stderr();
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
        if waits == "wait" {
            messages.finish(crate::test_process::TIMEOUT);
        }
        process::exit(0);
    }

    fn start(test: &str, value: &str, stderr: Stdio) -> Process {
        let test = format!("panics::tests::{test}");
        Process::start(&test, value.as_ref(), Stdio::null(), stderr)
    }

    #[test]
    fn a_panic_does_not_wait_for_whoever_reads_the_messages() {
        let (_reader, writer) = full_pipe();
        let mut process = start("panicking_process", "no", writer.into());
        assert!(process.wait().success());
    }

    #[test]
    fn panics_are_messages() {
        let (reader, writer) = io::pipe().unwrap();
        let mut process = start("panicking_process", "wait", writer.into());
        let reading = read(reader);
        assert!(process.wait().success());
        let text = reading.join().unwrap();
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

    /// More than a pipe can hold, so the message is only complete if the process waits for it.
    const LONG: usize = 200 << 10;

    /// Panics during another panic. The process ends then.
    #[test]
    #[ignore = "another test runs this"]
    fn aborting_process() {
        struct PanicAgain;

        impl Drop for PanicAgain {
            fn drop(&mut self) {
                panic!("the second");
            }
        }

        if std::env::var_os(VARIABLE).is_some() {
            report_to_stderr();
            let _again = PanicAgain;
            panic!("{}", "x".repeat(LONG));
        }
    }

    /// The standard library would write one more line itself, and wait for a reader.
    #[test]
    fn a_panic_that_ends_the_process_does_not_need_a_reader() {
        let (_reader, writer) = full_pipe();
        let mut process = start("aborting_process", "", writer.into());
        assert_eq!(process.wait().signal(), Some(libc::SIGABRT));
    }

    #[test]
    fn a_panic_that_ends_the_process_waits_for_its_message() {
        // On a busy host, the process can give up before everything is written.
        let is_complete = (0..20).any(|_| {
            let (mut reader, writer) = io::pipe().unwrap();
            let mut process = start("aborting_process", "", writer.into());
            // Without the wait, the process ends before anybody reads the rest.
            let mut first = [0];
            reader.read_exact(&mut first).unwrap();
            thread::sleep(TIMEOUT / 5);
            let reading = read(reader);
            assert_eq!(process.wait().signal(), Some(libc::SIGABRT));
            let text = reading.join().unwrap();
            assert!(text.starts_with("ivisor: error in TiVisor: "), "{text}");
            text.matches('x').count() == LONG
                && text.contains("tivisor: the second\n")
                && text.contains("tivisor: panic in a destructor during cleanup\n")
        });
        assert!(is_complete, "the process does not wait for its messages");
    }
}
