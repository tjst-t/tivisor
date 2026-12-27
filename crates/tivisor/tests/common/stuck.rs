//! Tells a guest that is slow, because the host is busy, from one that stands still.
//!
//! [`Patience`] ends the wait for a guest. [`Threads::describe`] then shows what its vCPUs
//! are doing, before and after a pause. The pause makes KVM look at everything that is
//! pending, so a guest that only continues afterwards had missed something.

#![allow(dead_code, reason = "no test file uses everything")]

use std::fmt::Write;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};
use std::{fs, thread};

use tivisor::vcpu::Vcpu;
use tivisor::vcpu_threads::VcpuThreads;

/// How long to watch the threads each time.
const WATCH: Duration = Duration::from_secs(2);
const TIMEOUT: Duration = Duration::from_secs(60);

/// The threads of the vCPUs, in the order of the IDs.
pub struct Threads {
    /// The directory of their process in `/proc`.
    process: String,
    ids: Vec<libc::pid_t>,
}

/// What the host says about one thread.
#[derive(Debug, Clone, Copy, Default)]
struct Usage {
    state: char,
    /// Host CPU on which it ran last.
    cpu: u32,
    ran: Duration,
    /// How long it was ready to run and had no CPU.
    waited: Duration,
    /// How often it has got a CPU.
    slices: u64,
}

impl Usage {
    /// Zeros if the thread has ended.
    fn of(process: &str, thread: libc::pid_t) -> Self {
        let read = |file| fs::read_to_string(format!("/proc/{process}/task/{thread}/{file}"));
        let numbers = read("schedstat").unwrap_or_default();
        let mut numbers = numbers.split_whitespace().map(|n| n.parse().unwrap_or(0));
        let mut next = || numbers.next().unwrap_or(0);
        let (ran, waited, slices) = (next(), next(), next());
        let stat = read("stat").unwrap_or_default();
        // The name before the last parenthesis can contain anything.
        let fields = stat.rsplit(')').next().unwrap_or("").split_whitespace();
        let fields: Vec<_> = fields.collect();
        Self {
            state: fields.first().and_then(|f| f.chars().next()).unwrap_or('?'),
            cpu: fields.get(36).and_then(|f| f.parse().ok()).unwrap_or(0),
            ran: Duration::from_nanos(ran),
            waited: Duration::from_nanos(waited),
            slices,
        }
    }
}

/// Whether a thread is in `KVM_RUN`, and the function of the kernel that waits.
fn place(process: &str, thread: libc::pid_t) -> (bool, String) {
    /// The number of `ioctl`, and `KVM_RUN` as the kernel prints it.
    const KVM_RUN: (&str, &str) = ("16", "0xae80");
    let read = |file| fs::read_to_string(format!("/proc/{process}/task/{thread}/{file}"));
    let call = read("syscall").unwrap_or_default();
    let mut call = call.split_whitespace();
    let is_in_kvm_run = (call.next(), call.nth(1)) == (Some(KVM_RUN.0), Some(KVM_RUN.1));
    let function = read("wchan").unwrap_or_default();
    (is_in_kvm_run, function.trim().to_owned())
}

/// How long to wait for a guest.
///
/// On a busy host, the vCPUs spend most of the time waiting for a CPU, and that time says
/// nothing about the guest. Only the rest counts: if all vCPUs together ran for 1 second
/// and waited for 9, a tenth of the time has passed. A guest that stands still waits for
/// nothing, so for it all of the time counts.
///
/// Only the threads of the vCPUs are looked at. If the guest waits for a thread of a device
/// that gets no CPU, that time counts in full. Counting all threads of the process would be
/// wrong, because other tests run in it at the same time.
pub struct Patience {
    limit: Duration,
    counted: Duration,
    end: Instant,
    /// The last time, and how long the threads had run and waited then.
    pub last: (Instant, Duration, Duration),
}

impl Patience {
    /// The limit for the time on the clock.
    pub const LONGEST: Duration = Duration::from_secs(900);
    /// Reading the usage of 255 threads takes a few milliseconds.
    pub const INTERVAL: Duration = Duration::from_secs(1);

    pub fn new(threads: &Threads, limit: Duration) -> Self {
        Self {
            limit,
            counted: Duration::ZERO,
            end: Instant::now() + Self::LONGEST,
            last: threads.total(),
        }
    }

    /// Call this often. Returns whether the time is over.
    pub fn is_over(&mut self, threads: &Threads) -> bool {
        if self.last.0.elapsed() >= Self::INTERVAL {
            self.count(threads);
        }
        self.counted >= self.limit || Instant::now() >= self.end
    }

    /// Watches other threads from now on. `old` are those until now.
    pub fn change(&mut self, old: &Threads, new: &Threads) {
        self.count(old);
        self.last = new.total();
    }

    /// The time that counts, until now.
    fn count(&mut self, threads: &Threads) -> Duration {
        let now = threads.total();
        let ran = now.1.saturating_sub(self.last.1);
        let waited = now.2.saturating_sub(self.last.2);
        self.counted += effective(now.0 - self.last.0, ran, waited);
        self.last = now;
        self.counted
    }
}

/// Finds a guest that stood still for a while and then went on. Its test succeeds, so
/// nobody would notice.
pub struct Silence {
    /// When the last output came, and the time that counted until then.
    pub last: (Instant, Duration),
    longest: Duration,
    /// A longer one gives a warning.
    limit: Duration,
}

impl Silence {
    /// Without much load, the longest silence of all tests was 7 s.
    const SUSPICIOUS: Duration = Duration::from_secs(20);

    pub fn new() -> Self {
        Self::with_limit(Self::SUSPICIOUS)
    }

    pub fn with_limit(limit: Duration) -> Self {
        Self {
            last: (Instant::now(), Duration::ZERO),
            longest: Duration::ZERO,
            limit,
        }
    }

    /// Whether the silence at this moment is so long.
    pub fn is_longer_than(&self, time: Duration, patience: &Patience) -> bool {
        patience.counted.saturating_sub(self.last.1) >= time
    }

    /// Call this after each output, and at the end.
    pub fn ends(&mut self, patience: &mut Patience, threads: &Threads) {
        // Short ones do not matter, and there are many.
        if self.last.0.elapsed() >= Patience::INTERVAL {
            let silence = patience.count(threads).saturating_sub(self.last.1);
            self.longest = self.longest.max(silence);
        }
        self.last = (Instant::now(), patience.counted);
    }

    /// The warning, if there is a reason for one.
    pub fn warning(&self) -> Option<String> {
        (self.longest >= self.limit).then(|| {
            let test = thread::current().name().unwrap_or("?").to_owned();
            format!(
                "WARNING: {test}: the guest printed nothing for {:?}, not counting the time without a CPU",
                self.longest
            )
        })
    }
}

/// Prints a line that is also visible if the test succeeds. `cargo test` hides only what
/// the print macros write.
pub fn print_always(line: &str) {
    use std::io::Write;
    let _ = std::io::stderr().write_all(format!("\n{line}\n").as_bytes());
}

/// The part of `time` that says something about a guest whose vCPUs together ran and waited
/// for a CPU for so long.
pub fn effective(time: Duration, ran: Duration, waited: Duration) -> Duration {
    if waited.is_zero() {
        return time;
    }
    let share = waited.as_secs_f64() / (ran + waited).as_secs_f64();
    time - time.mul_f64(share).min(waited).min(time)
}

/// Waits until `look` returns something. This is only for tests that run alone in their process,
/// because here the time without a CPU of all other threads does not count. So it is right for
/// what a machine does with several threads, also before its vCPUs exist.
#[track_caller]
pub fn wait_alone<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let mut threads = Threads::of_others();
    let mut patience = Patience::new(&threads, TIMEOUT);
    loop {
        if let Some(result) = look() {
            return result;
        }
        if patience.last.0.elapsed() >= Patience::INTERVAL {
            let now = Threads::of_others();
            patience.change(&threads, &now);
            threads = now;
            assert!(!patience.is_over(&threads), "timeout: {what}");
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// Runs a guest with one vCPU on another thread, and returns the result of `run`. A guest that
/// hangs fails the test instead of blocking it.
pub fn run_or_fail<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static) -> T {
    let (sender, result) = mpsc::channel();
    let (thread_sender, thread) = mpsc::channel();
    thread::spawn(move || {
        // SAFETY: this call has no preconditions.
        thread_sender.send(unsafe { libc::gettid() }).unwrap();
        // The test may have failed already.
        let _ = sender.send(run());
    });
    let watched = Threads::of([thread.recv().unwrap()]);
    let mut patience = Patience::new(&watched, TIMEOUT);
    loop {
        match result.recv_timeout(Duration::from_millis(100)) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Disconnected) => panic!("the thread of the guest has failed"),
            Err(RecvTimeoutError::Timeout) => {
                assert!(!patience.is_over(&watched), "the guest does not end");
            }
        }
    }
}

impl Threads {
    /// Of this process. They may have ended.
    pub fn of(ids: impl IntoIterator<Item = libc::pid_t>) -> Self {
        Self {
            process: "self".into(),
            ids: ids.into_iter().collect(),
        }
    }

    /// The vCPUs that another process has now. There are none before it creates its VM, and after
    /// a restart of the guest, they are others. This is for [`Patience`]. [`Self::watch`] cannot
    /// see whether they are in `KVM_RUN` if that process does not let others look into it.
    pub fn vcpus_of(process: u32) -> Self {
        let threads = fs::read_dir(format!("/proc/{process}/task"));
        let ids = threads.into_iter().flatten().filter_map(|thread| {
            let thread = thread.ok()?;
            let name = fs::read_to_string(thread.path().join("comm")).ok()?;
            let id = thread.file_name().to_str()?.parse().ok()?;
            name.starts_with("vcpu-").then_some(id)
        });
        Self {
            process: process.to_string(),
            ids: ids.collect(),
        }
    }

    /// All of this process except for the one that calls this. That one looks for something again
    /// and again, and how long it waits for a CPU says nothing about the others.
    fn of_others() -> Self {
        // SAFETY: this call has no preconditions.
        let own = unsafe { libc::gettid() };
        let threads = fs::read_dir("/proc/self/task").unwrap();
        let ids = threads.filter_map(|thread| thread.ok()?.file_name().to_str()?.parse().ok());
        Self::of(ids.filter(|&id| id != own))
    }

    /// The vCPUs must be paused or not have been started yet.
    pub fn new(threads: &mut VcpuThreads) -> Self {
        let paused = threads.pause(TIMEOUT).unwrap();
        // SAFETY: this call has no preconditions.
        Self::of(paused.on_each(|_| unsafe { libc::gettid() }).unwrap())
    }

    fn usage(&self) -> Vec<Usage> {
        let usage = |&thread| Usage::of(&self.process, thread);
        self.ids.iter().map(usage).collect()
    }

    /// The time, and how long the threads have run and waited for a CPU.
    fn total(&self) -> (Instant, Duration, Duration) {
        let usage = self.usage();
        (
            Instant::now(),
            usage.iter().map(|u| u.ran).sum(),
            usage.iter().map(|u| u.waited).sum(),
        )
    }

    /// Writes one line for each vCPU, without disturbing it. Returns which of them were asleep all
    /// the time, and are in `KVM_RUN`.
    pub fn watch(&self, time: Duration, text: &mut String) -> Vec<bool> {
        let (before, start) = (self.usage(), Instant::now());
        thread::sleep(time);
        let after = self.usage();
        let _ = writeln!(
            text,
            "threads during {:?}; load: {}",
            start.elapsed(),
            fs::read_to_string("/proc/loadavg")
                .unwrap_or_default()
                .trim()
        );
        let mut asleep = Vec::new();
        for (id, (a, b)) in before.iter().zip(&after).enumerate() {
            let (is_in_kvm_run, function) = place(&self.process, self.ids[id]);
            let did_nothing =
                (a.state, b.state) == ('S', 'S') && (a.ran, a.slices) == (b.ran, b.slices);
            asleep.push(is_in_kvm_run && did_nothing);
            let call = if is_in_kvm_run { "in" } else { "not in" };
            let _ = writeln!(
                text,
                "  vcpu {id:3} {}{} {call} KVM_RUN ({function}) cpu {:2} ran {:?} waited {:?} slices {} (in total {:?} {:?} {})",
                a.state,
                b.state,
                b.cpu,
                b.ran.saturating_sub(a.ran),
                b.waited.saturating_sub(a.waited),
                b.slices.saturating_sub(a.slices),
                b.ran,
                b.waited,
                b.slices,
            );
        }
        asleep
    }

    /// Watches the guest, pauses it to read the registers, and lets it go on for a while.
    /// `output` returns how many bytes the guest has written so far.
    pub fn describe(&self, threads: &mut VcpuThreads, mut output: impl FnMut() -> usize) -> String {
        let mut text = String::new();
        let before = output();
        self.watch(WATCH, &mut text);
        let _ = writeln!(text, "new output before the pause: {}", output() - before);
        for round in ["first", "second"] {
            let start = Instant::now();
            let states = match threads.pause(TIMEOUT) {
                Ok(paused) => paused.on_each(describe_vcpu).unwrap_or_default(),
                Err(e) => {
                    let _ = writeln!(text, "no pause: {e}");
                    return text;
                }
            };
            let _ = writeln!(text, "{round} pause, after {:?}:", start.elapsed());
            for state in states {
                let _ = writeln!(text, "  {state}");
            }
            let before = output();
            if let Err(e) = threads.resume(TIMEOUT) {
                let _ = writeln!(text, "cannot continue: {e}");
                return text;
            }
            self.watch(WATCH, &mut text);
            let _ = writeln!(text, "new output after the pause: {}", output() - before);
        }
        text
    }
}

/// One line about a paused vCPU.
pub fn describe_vcpu(vcpu: &Vcpu) -> String {
    let mut text = format!("vcpu {:3}", vcpu.id());
    match vcpu.state() {
        Ok(s) => {
            let (r, e) = (&s.general, &s.events);
            let _ = write!(
                text,
                " mp {} rip {:x} cpl {} flags {:x} rsp {:x} cr3 {:x} cr2 {:x} cr8 {} \
                 interrupt {}/{:x}/{} nmi {}/{}/{} exception {}/{}/{}",
                s.mp_state,
                r.rip,
                s.special.cs.dpl,
                r.rflags,
                r.rsp,
                s.special.cr3,
                s.special.cr2,
                s.special.cr8,
                e.interrupt.injected,
                e.interrupt.nr,
                e.interrupt.shadow,
                e.nmi.injected,
                e.nmi.pending,
                e.nmi.masked,
                e.exception.injected,
                e.exception.pending,
                e.exception.nr,
            );
        }
        Err(e) => {
            let _ = write!(text, " state: {e}");
        }
    }
    match vcpu.interrupt_report() {
        Ok(report) => {
            let _ = write!(text, " {report}");
        }
        Err(e) => {
            let _ = write!(text, " LAPIC: {e}");
        }
    }
    text
}
