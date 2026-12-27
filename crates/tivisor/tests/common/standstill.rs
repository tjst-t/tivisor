//! What a vCPU does that makes no progress, and whether it goes on after a stop.
//!
//! Rarely, on a busy host, a test that uses KVM without TiVisor waited in vain for a halted vCPU. If
//! the thread of such a vCPU sleeps in `KVM_RUN`, [`Wait`] stops the vCPU once, notes its state, and
//! lets it continue:
//!
//! - It goes on, and an interrupt was in its LAPIC that it could take: the test continues, and
//!   prints the state in any case.
//! - It goes on, but no such interrupt was there: the test fails.
//! - It does not go on: the test fails after its usual limit, and shows the state.
//!
//! **Do not use [`Wait`] for tests of TiVisor.** A stop can hide its mistakes: it can deliver the
//! report of an EOI that was late, and the interrupt that follows is then in the LAPIC, as if it had
//! waited. Such a test has to fail, and can call [`examine`] or [`Threads::describe`] before.

#![allow(dead_code, reason = "no test file uses everything")]

use std::fmt::Write;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use kvm_bindings::{KVM_MP_STATE_HALTED, KVM_MP_STATE_RUNNABLE, kvm_regs, kvm_vcpu_events};
use tivisor::machine::MachineHandle;
use tivisor::vcpu_state::{LapicState, VcpuState};

use super::stuck::{Threads, print_always};

/// In all tests of this process.
static FORGIVEN: AtomicU32 = AtomicU32::new(0);

/// For one operation on a machine.
const LIMIT: Duration = Duration::from_secs(60);

/// When to look at a vCPU, and how long to watch its thread first.
#[derive(Clone, Copy)]
pub struct Times {
    pub before_look: Duration,
    pub watch: Duration,
}

impl Times {
    pub const NORMAL: Self = Self {
        before_look: Duration::from_secs(5),
        watch: Duration::from_secs(2),
    };
}

/// A stopped vCPU.
pub struct Look {
    text: String,
    /// An interrupt that the vCPU would take next.
    waiting: Option<u8>,
}

impl Look {
    pub fn new(
        id: u32,
        mp_state: u32,
        regs: &kvm_regs,
        events: &kvm_vcpu_events,
        lapic: &LapicState,
    ) -> Self {
        const IF: u64 = 1 << 9;
        let vectors = |has: fn(&LapicState, u8) -> bool| -> Vec<u8> {
            (0..=255).filter(|&vector| has(lapic, vector)).collect()
        };
        let requested = vectors(LapicState::is_requested);
        let in_service = vectors(LapicState::is_in_service);
        let task_priority = lapic.as_bytes()[0x80];
        // Only a higher class interrupts another one.
        let class = in_service.last().unwrap_or(&0).max(&task_priority) >> 4;
        let is_open = regs.rflags & IF != 0
            && events.interrupt.shadow == 0
            && [KVM_MP_STATE_RUNNABLE, KVM_MP_STATE_HALTED].contains(&mp_state);
        let waiting = requested.last().copied();
        Self {
            text: format!(
                "vCPU {id}: state {mp_state}, RIP {:#x}, IF {}, shadow {}, injected {}/{:#x}, \
                 IRR {requested:x?}, ISR {in_service:x?}, TPR {task_priority:#x}",
                regs.rip,
                u8::from(regs.rflags & IF != 0),
                events.interrupt.shadow,
                events.interrupt.injected,
                events.interrupt.nr,
            ),
            waiting: waiting.filter(|vector| is_open && vector >> 4 > class),
        }
    }

    fn of_state(state: &VcpuState) -> Self {
        let (regs, events) = (&state.general, &state.events);
        Self::new(state.id, state.mp_state, regs, events, &state.lapic)
    }
}

/// One wait for a vCPU.
pub struct Wait {
    since: Instant,
    times: Times,
    /// The vCPU after the stop: whether an interrupt waited for it.
    stopped: Option<bool>,
    text: String,
}

impl Wait {
    pub fn new(times: Times) -> Self {
        Self {
            since: Instant::now(),
            times,
            stopped: None,
            text: String::new(),
        }
    }

    /// Call this often while the vCPU does not do what the test waits for. If that takes long and
    /// its thread sleeps in `KVM_RUN`, calls `stop` once, which stops it, looks at it and lets it
    /// continue.
    pub fn check(
        &mut self,
        thread: &Threads,
        is_done: impl FnOnce() -> bool,
        stop: impl FnOnce() -> Look,
    ) {
        if self.stopped.is_some() || self.since.elapsed() < self.times.before_look {
            return;
        }
        // This is also the time until the next check, if the vCPU is only slow.
        self.text = format!("waited for {:?}\n", self.since.elapsed());
        let asleep = thread.watch(self.times.watch, &mut self.text);
        assert_eq!(asleep.len(), 1);
        // A vCPU that has done it may sleep.
        if asleep[0] && !is_done() {
            self.note(&stop());
        }
    }

    /// What the vCPU did when it was stopped.
    pub fn note(&mut self, look: &Look) {
        let _ = writeln!(self.text, "  {}", look.text);
        self.stopped = Some(look.waiting.is_some());
    }

    /// What it means that the vCPU has done it. `Some` if it needed the stop, and an error if that
    /// is no excuse.
    pub fn verdict(self) -> Result<Option<String>, String> {
        match self.stopped {
            None => Ok(None),
            Some(true) => Ok(Some(self.text)),
            Some(false) => Err(self.text),
        }
    }

    /// Call this when the vCPU has done it. Fails if the stop could have hidden a mistake.
    #[track_caller]
    pub fn succeeded(self) {
        match self.verdict() {
            Ok(None) => {}
            Ok(Some(text)) => {
                let count = FORGIVEN.fetch_add(1, Ordering::SeqCst) + 1;
                let test = std::thread::current().name().unwrap_or("?").to_owned();
                print_always(&format!(
                    "WARNING: {test}: a vCPU went on only after a stop ({count} in this process):\n\
                     {text}"
                ));
            }
            Err(text) => {
                panic!("the vCPU went on after a stop, but no interrupt had waited:\n{text}")
            }
        }
    }

    /// Whether the vCPU has had so much time.
    pub fn is_over(&self, limit: Duration) -> bool {
        self.since.elapsed() >= limit
    }

    /// For the message of a failure.
    pub fn text(&self) -> &str {
        &self.text
    }
}

/// Prints how often a stop was needed.
pub fn print_count() {
    let count = FORGIVEN.load(Ordering::SeqCst);
    println!("{count} vCPUs went on only after a stop");
}

/// For the message of a failure, because a machine stands still: what its vCPUs do, and whether the
/// guest goes on after a stop. `save` stops the machine and leaves it paused, and returns its vCPUs
/// and more text. This never makes a failure a success.
pub fn examine(
    machine: &MachineHandle,
    save: impl FnOnce() -> Result<(Vec<VcpuState>, String), String>,
    progress: impl Fn() -> String,
) -> String {
    let status = machine.status();
    let mut text = format!("{status:?}\n");
    let before = progress();
    let threads = Threads::of(status.vcpus.iter().map(|vcpu| vcpu.thread));
    threads.watch(Times::NORMAL.watch, &mut text);
    let is_standing = progress() == before;
    match save() {
        Err(e) => return text + &e,
        Ok((vcpus, more)) => {
            for state in &vcpus {
                let look = Look::of_state(state);
                let _ = writeln!(text, "  {}, waiting: {:x?}", look.text, look.waiting);
            }
            text += &more;
        }
    }
    let before = progress();
    if let Err(e) = machine.resume(LIMIT) {
        return text + &format!("cannot continue: {e}");
    }
    std::thread::sleep(Times::NORMAL.watch);
    let after = progress();
    let goes_on = if after == before {
        "stands still"
    } else {
        "goes on"
    };
    let _ = writeln!(
        text,
        "stood still before the stop: {is_standing}. Now it {goes_on}:\n{after}"
    );
    text
}
