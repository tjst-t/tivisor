//! Runs all vCPUs of a VM, each on a thread of its own, and stops and continues them
//! together (S-V4, S-V6, D-3).
//!
//! The owner sets a goal for all vCPUs, and each vCPU reports its phase. Both are states
//! and not messages, so a vCPU that is late cannot confuse one request with another.
//! Once the goal is to end, it never changes again. Any vCPU that ends sets it, whatever
//! the reason is, so no thread is left behind.

use std::fmt;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::bus::Bus;
use crate::control::ControlHandle;
use crate::stop::StopHandle;
use crate::vcpu::{AbnormalExit, Stop, Vcpu};
use crate::vm::VmError;

/// How long to wait for an answer before sending a request again. One request should
/// be enough, so this only limits the damage of an unknown error.
const REPEAT: Duration = Duration::from_secs(1);

/// What all vCPUs have to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Goal {
    Run,
    Pause,
    End,
}

/// What one vCPU is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Running,
    /// Outside `KVM_RUN`, with no pending access and no unfinished change. This is the
    /// "complete" stage of S-V4.
    Paused,
    /// The thread does not use the vCPU any more.
    Ended,
}

/// Something that the thread of a paused vCPU does for the owner.
type Work = Arc<dyn Fn(&Vcpu) + Send + Sync>;

struct State {
    goal: Goal,
    /// Indexed like `Shared::stops`.
    phases: Vec<Phase>,
    work: Vec<Option<Work>>,
    /// Dropped at the end, so that it does not keep the control thread waiting.
    control: Option<ControlHandle>,
}

struct Shared {
    state: Mutex<State>,
    /// Signalled when the goal changes or there is work.
    goal_changed: Condvar,
    /// Signalled when a phase changes.
    phase_changed: Condvar,
    stops: Vec<StopHandle>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_goal(&self, goal: Goal) {
        let mut state = self.lock();
        if state.goal == Goal::End {
            return;
        }
        state.goal = goal;
        if let Some(control) = &state.control {
            // Under the lock, so that the last goal is also the last message.
            control.allow_delays(goal == Goal::Run);
            if goal == Goal::End {
                control.abandon_waits();
            }
        }
        if goal == Goal::End {
            state.control = None;
        }
        drop(state);
        self.goal_changed.notify_all();
        if goal != Goal::Run {
            // After the goal, because a vCPU withdraws the request only when it sees the
            // goal to run.
            self.stops.iter().for_each(StopHandle::request);
        }
    }

    /// Waits until every vCPU is in `phase`.
    fn wait_for(&self, phase: Phase, timeout: Duration) -> Result<(), ThreadsError> {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        loop {
            if state.goal == Goal::End && phase != Phase::Ended {
                return Err(ThreadsError::Ended);
            }
            let phases = (0u32..).zip(&state.phases);
            let missing: Vec<_> = phases
                .filter(|(_, p)| **p != phase)
                .map(|(i, _)| i)
                .collect();
            if missing.is_empty() {
                return Ok(());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(ThreadsError::NoAnswer(missing));
            }
            let (next, result) = self
                .phase_changed
                .wait_timeout(state, left.min(REPEAT))
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
            if result.timed_out() && phase != Phase::Running {
                missing
                    .iter()
                    .for_each(|&i| self.stops[i as usize].request());
            }
        }
    }

    /// Called by the thread of a vCPU while it does not run. Returns true when the vCPU
    /// has to run, and false when the thread has to end.
    fn wait_for_goal(&self, index: usize, vcpu: &Vcpu) -> bool {
        let mut state = self.lock();
        state.phases[index] = Phase::Paused;
        self.phase_changed.notify_all();
        loop {
            match state.goal {
                Goal::End => return false,
                Goal::Run => {
                    self.stops[index].withdraw();
                    state.phases[index] = Phase::Running;
                    self.phase_changed.notify_all();
                    return true;
                }
                Goal::Pause => {
                    if let Some(work) = state.work[index].take() {
                        drop(state);
                        work(vcpu);
                        drop(work);
                        state = self.lock();
                    } else {
                        let result = self.goal_changed.wait(state);
                        state = result.unwrap_or_else(PoisonError::into_inner);
                    }
                }
            }
        }
    }
}

/// Reports the end of a thread, also when a device panicked.
struct ReportEnd {
    shared: Arc<Shared>,
    index: usize,
}

impl Drop for ReportEnd {
    fn drop(&mut self) {
        self.shared.set_goal(Goal::End);
        let mut state = self.shared.lock();
        state.phases[self.index] = Phase::Ended;
        // Whoever waits for the result must not wait any longer.
        state.work[self.index] = None;
        drop(state);
        self.shared.phase_changed.notify_all();
    }
}

type ThreadResult = (Vcpu, Result<(), Box<AbnormalExit>>);

fn run_vcpu(
    mut vcpu: Vcpu,
    index: usize,
    shared: &Shared,
    bus: &dyn Bus,
    control: &ControlHandle,
) -> ThreadResult {
    let mut interrupted = false;
    while shared.wait_for_goal(index, &vcpu) {
        if interrupted {
            vcpu.announce_pause();
        }
        match vcpu.run(bus, control) {
            Ok(Stop::Requested) => interrupted = true,
            Ok(Stop::Terminated) => break,
            Err(e) => return (vcpu, Err(e)),
        }
    }
    (vcpu, Ok(()))
}

/// Why the vCPUs did not do what was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadsError {
    /// At least one vCPU has ended, so the others end too. [`VcpuThreads::end`] tells
    /// the reason.
    Ended,
    /// These vCPUs did not answer in time, for example because a device blocks them.
    NoAnswer(Vec<u32>),
}

impl fmt::Display for ThreadsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ended => write!(f, "the vCPUs have ended"),
            Self::NoAnswer(ids) => write!(f, "vCPUs {ids:?} did not answer in time"),
        }
    }
}

impl std::error::Error for ThreadsError {}

/// Why one vCPU ended the VM.
#[derive(Debug)]
pub enum Failure {
    /// The vCPU cannot continue.
    Abnormal(Box<AbnormalExit>),
    /// The thread of this vCPU panicked, which is an error of the VMM.
    Panicked(u32),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Abnormal(e) => e.fmt(f),
            Self::Panicked(id) => write!(f, "the thread of vCPU {id} panicked"),
        }
    }
}

impl std::error::Error for Failure {}

/// All vCPUs after their threads have ended.
#[derive(Debug)]
pub struct Ended {
    /// The vCPUs, for example to read their registers. One whose thread panicked is
    /// missing.
    pub vcpus: Vec<Vcpu>,
    /// Empty if the vCPUs ended because they were asked to, or because the guest reset
    /// or turned off the VM. Otherwise a failure is the reason to report, even if the
    /// guest did that at the same time (S-V6).
    pub failures: Vec<Failure>,
}

/// The threads that run the vCPUs of a VM.
///
/// If one vCPU ends, all of them do. The threads then drop their [`ControlHandle`]s. If
/// there is no other handle, [`Control::run`](crate::control::Control::run) therefore
/// returns in every case in which the VM ends. The owner can wait for that, and then has
/// to call [`Self::end`].
///
/// Do not call the methods on the control thread. They wait for changes that vCPUs have
/// asked for.
///
/// Dropping this value asks the threads to end, but does not wait for them.
pub struct VcpuThreads {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<ThreadResult>>,
}

impl fmt::Debug for VcpuThreads {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.shared.lock();
        f.debug_struct("VcpuThreads")
            .field("goal", &state.goal)
            .field("phases", &state.phases)
            .finish_non_exhaustive()
    }
}

impl VcpuThreads {
    /// Creates the threads. The vCPUs are paused until the first call of
    /// [`Self::resume`].
    ///
    /// `vcpus` are all vCPUs of the VM, in the order of their IDs, as
    /// [`Vm::create_vcpus`](crate::vm::Vm::create_vcpus) returns them.
    pub fn new(
        vcpus: Vec<Vcpu>,
        bus: Arc<dyn Bus + Send + Sync>,
        control: ControlHandle,
    ) -> Result<Self, VmError> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                goal: Goal::Pause,
                phases: vec![Phase::Paused; vcpus.len()],
                work: vec![None; vcpus.len()],
                control: Some(control.clone()),
            }),
            goal_changed: Condvar::new(),
            phase_changed: Condvar::new(),
            stops: vcpus.iter().map(Vcpu::stop_handle).collect(),
        });
        let mut threads = Self {
            shared,
            threads: Vec::with_capacity(vcpus.len()),
        };
        for (index, vcpu) in vcpus.into_iter().enumerate() {
            debug_assert_eq!(index, vcpu.id() as usize);
            let shared = Arc::clone(&threads.shared);
            let (bus, control) = (Arc::clone(&bus), control.clone());
            let thread = thread::Builder::new()
                .name(format!("vcpu-{index}"))
                .spawn(move || {
                    let end = ReportEnd { shared, index };
                    run_vcpu(vcpu, index, &end.shared, &*bus, &control)
                });
            match thread {
                Ok(thread) => threads.threads.push(thread),
                Err(e) => {
                    threads.abandon();
                    return Err(VmError::StartThread(e));
                }
            }
        }
        Ok(threads)
    }

    /// Ends the threads that exist, although not all could be created.
    fn abandon(mut self) {
        self.shared.set_goal(Goal::End);
        for thread in std::mem::take(&mut self.threads) {
            // They are paused, so none of them can fail or take long.
            let _ = thread.join();
        }
    }

    /// Lets another thread end all vCPUs. It keeps the VM alive.
    pub(crate) fn end_request(&self) -> EndRequest {
        EndRequest(Arc::clone(&self.shared))
    }

    /// Lets all vCPUs run. Returns when all of them have left the pause.
    pub fn resume(&mut self, timeout: Duration) -> Result<(), ThreadsError> {
        self.shared.set_goal(Goal::Run);
        self.shared.wait_for(Phase::Running, timeout)
    }

    /// Stops all vCPUs. When this returns, none of them has a pending access, and all
    /// changes that they asked for are done. A vCPU that waits for the I/O of a device
    /// therefore does not answer before that is finished (S-E7).
    ///
    /// The vCPUs stay paused until [`Self::resume`], also if the result is dropped. After
    /// [`ThreadsError::NoAnswer`] the request is still valid, so the owner can wait again
    /// with another call, resume, or end.
    pub fn pause(&mut self, timeout: Duration) -> Result<Paused<'_>, ThreadsError> {
        self.shared.set_goal(Goal::Pause);
        self.shared.wait_for(Phase::Paused, timeout)?;
        Ok(Paused(&self.shared))
    }

    /// Ends all threads, whatever the vCPUs are doing.
    ///
    /// After [`ThreadsError::NoAnswer`], threads are left that use the VM. The process
    /// should end soon.
    pub fn end(mut self, timeout: Duration) -> Result<Ended, ThreadsError> {
        self.shared.set_goal(Goal::End);
        self.shared.wait_for(Phase::Ended, timeout)?;
        let mut ended = Ended {
            vcpus: Vec::with_capacity(self.threads.len()),
            failures: Vec::new(),
        };
        for (id, thread) in (0..).zip(std::mem::take(&mut self.threads)) {
            match thread.join() {
                Ok((vcpu, result)) => {
                    ended.vcpus.push(vcpu);
                    ended.failures.extend(result.err().map(Failure::Abnormal));
                }
                Err(_) => ended.failures.push(Failure::Panicked(id)),
            }
        }
        Ok(ended)
    }
}

/// Asks all vCPUs of a [`VcpuThreads`] to end.
pub(crate) struct EndRequest(Arc<Shared>);

impl EndRequest {
    /// Does not wait. The owner still has to call [`VcpuThreads::end`].
    pub(crate) fn send(&self) {
        self.0.set_goal(Goal::End);
    }
}

impl Drop for VcpuThreads {
    fn drop(&mut self) {
        self.shared.set_goal(Goal::End);
    }
}

/// Proof that all vCPUs are paused. Their states belong to the same point in time.
///
/// KVM can still hold an EOI that it has not reported yet (S-L1).
#[derive(Debug)]
pub struct Paused<'a>(&'a Shared);

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shared").finish_non_exhaustive()
    }
}

impl Paused<'_> {
    /// Calls `f` for every vCPU on its own thread, all at the same time. Returns the
    /// results in the order of the IDs, or `None` if a call panicked, which ends the VM.
    pub fn on_each<T: Send + 'static>(
        &self,
        f: impl Fn(&Vcpu) -> T + Send + Sync + 'static,
    ) -> Option<Vec<T>> {
        let (sender, results) = mpsc::channel();
        let work: Work = Arc::new(move |vcpu| {
            // The receiver exists until all senders are gone.
            let _ = sender.send((vcpu.id(), f(vcpu)));
        });
        let mut state = self.0.lock();
        let count = state.work.len();
        if state.goal == Goal::End {
            return None;
        }
        state.work.fill(Some(work));
        drop(state);
        self.0.goal_changed.notify_all();
        let mut results: Vec<_> = results.iter().collect();
        results.sort_unstable_by_key(|(id, _)| *id);
        let results: Vec<_> = results.into_iter().map(|(_, result)| result).collect();
        (results.len() == count).then_some(results)
    }
}
