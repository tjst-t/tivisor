//! Runs all vCPUs of a VM, each on a thread of its own, and stops and continues them
//! together (S-V4, S-V6, D-3).
//!
//! The owner sets a goal for all vCPUs, and each vCPU reports its phase. Both are states
//! and not messages, so a vCPU that is late cannot confuse one request with another.
//! Once the goal is to end, it never changes again. Any vCPU that ends sets it, whatever
//! the reason is, so no thread is left behind.

use std::fmt;
use std::io;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kvm_bindings::{
    KVMIO, kvm_debugregs, kvm_device_attr, kvm_lapic_state, kvm_mp_state, kvm_msrs,
    kvm_nested_state, kvm_regs, kvm_sregs, kvm_sregs2, kvm_vcpu_events, kvm_xcrs, kvm_xsave,
};

use tivisor_common::generation::Generation;

use crate::bus::Bus;
use crate::control::{ControlHandle, Event};
use crate::on_panic;
use crate::seccomp::{self, Allowed};
use crate::stop::{REPEAT, StopHandle};
use crate::stop_time::{Outside, StopTime};
use crate::uefi_variables::VariablesFault;
use crate::vcpu::{AbnormalExit, ExitReason, Stop, Vcpu, keep_causes};
use crate::vm::VmError;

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
    /// Whether the vCPUs were ever allowed to run.
    has_started: bool,
    /// Indexed like `Shared::stops`, which is not always the ID.
    phases: Vec<Phase>,
    /// Which vCPUs have begun to run since all were last asked to pause. [`Phase::Running`] does not
    /// tell that, because a device can block a vCPU over several pauses.
    have_begun: Vec<bool>,
    work: Vec<Option<Work>>,
    /// The control thread has to know when all are paused ([`ThreadsHandle::pause_and_tell`]).
    tells_pause: bool,
    stop_time: StopTime,
    /// Dropped at the end, so that it does not keep the control thread waiting.
    control: Option<ControlHandle>,
}

/// Why vCPUs have failed until now, except for triple faults, which can be a reset. This is
/// known before the threads have ended, and keeps nothing of the VM.
#[derive(Debug, Default)]
pub(crate) struct Failures(Mutex<Vec<(Option<ExitReason>, String)>>);

impl Failures {
    fn lock(&self) -> MutexGuard<'_, Vec<(Option<ExitReason>, String)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn add(&self, failure: String) {
        self.lock().push((None, failure));
    }

    fn add_exit(&self, exit: &AbnormalExit) {
        let failure = (Some(exit.reason.clone()), exit.to_string());
        self.lock().push(failure);
    }

    /// The text of all failures, or `None` if there is none.
    ///
    /// Until the threads have ended, the cause can be missing. [`VcpuThreads::end`] always has
    /// it.
    pub(crate) fn text(&self) -> Option<String> {
        let mut failures = self.lock().clone();
        keep_causes(&mut failures, |(reason, _)| reason.as_ref());
        let texts: Vec<_> = failures.into_iter().map(|(_, text)| text).collect();
        (!texts.is_empty()).then(|| texts.join("\n"))
    }
}

struct Shared {
    failures: Arc<Failures>,
    state: Mutex<State>,
    /// Signalled when the goal changes or there is work.
    goal_changed: Condvar,
    /// Signalled when a phase changes.
    phase_changed: Condvar,
    stops: Vec<StopHandle>,
    /// When the vCPUs do not run, although they may.
    outside: Vec<Arc<Outside>>,
    /// The IDs of the vCPUs.
    ids: Vec<u32>,
    /// Held while there is work, because each vCPU has a place for only one.
    working: Mutex<()>,
}

impl State {
    fn is_paused(&self) -> bool {
        self.goal == Goal::Pause && self.phases.iter().all(|p| *p == Phase::Paused)
    }

    /// Tells the control thread that all are paused, if they are and it wants to know that. What the
    /// vCPUs have asked for comes before that.
    fn tell_pause(&mut self) {
        if self.tells_pause && self.is_paused() {
            self.tells_pause = false;
            if let Some(control) = &self.control {
                control.vcpus_are_paused();
            }
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_goal(self: &Arc<Self>, goal: Goal) {
        let mut state = self.lock();
        if state.goal == Goal::End {
            return;
        }
        let now = Instant::now();
        match goal {
            Goal::Run => {
                if state.goal == Goal::Pause
                    && let Some(stopped) = state.stop_time.if_long(now)
                    && let Some(control) = &state.control
                {
                    control.send_event(Event::LongStop { stopped });
                }
                state.stop_time.allow(now);
                state.tells_pause = false;
            }
            // Before the vCPUs really stop, so that the time is not too short.
            Goal::Pause => {
                state.stop_time = self.stop_time_of_pause(&state, now);
                state.have_begun.fill(false);
            }
            Goal::End => {}
        }
        state.goal = goal;
        state.has_started |= goal == Goal::Run;
        if let Some(control) = &state.control {
            // Under the lock, so that the last goal is also the last message.
            control.allow_delays(goal == Goal::Run);
            if goal == Goal::End {
                // Weak, because a control thread that never runs must not keep the VM.
                let shared = Arc::downgrade(self);
                control.begin_end(move || {
                    if let Some(shared) = shared.upgrade() {
                        shared.request_stops();
                    }
                });
            }
        }
        if goal == Goal::End {
            state.control = None;
        }
        drop(state);
        self.goal_changed.notify_all();
        if goal == Goal::End {
            // Whoever waits for something else can stop that now.
            self.phase_changed.notify_all();
        }
        if goal != Goal::Run {
            // After the goal, because a vCPU withdraws the request only when it sees the
            // goal to run.
            self.request_stops();
        }
    }

    /// How long the guest will have been stopped if a pause begins now.
    fn stop_time_of_pause(&self, state: &State, now: Instant) -> StopTime {
        let vcpus = state.have_begun.iter().zip(&self.outside);
        let runs = vcpus.map(|(has_begun, outside)| has_begun.then(|| outside.run()));
        let mut stop_time = state.stop_time;
        stop_time.stop(now, runs);
        stop_time
    }

    /// Those that are not running keep the request until they run.
    fn request_stops(&self) {
        self.stops.iter().for_each(StopHandle::request);
    }

    /// Waits until every vCPU is in `phase`. Without a deadline, there is no limit.
    fn wait_for(&self, phase: Phase, deadline: Option<Instant>) -> Result<(), ThreadsError> {
        let mut state = self.lock();
        loop {
            if state.goal == Goal::End && phase != Phase::Ended {
                return Err(ThreadsError::Ended);
            }
            let phases = state.phases.iter().enumerate();
            let missing: Vec<_> = phases
                .filter(|(_, p)| **p != phase)
                .map(|(i, _)| i)
                .collect();
            if missing.is_empty() {
                return Ok(());
            }
            // Only a disk pauses the vCPUs while somebody waits for this, and they may never run.
            if phase == Phase::Running && state.goal == Goal::Pause {
                return Ok(());
            }
            let left = time_left(deadline);
            if left.is_zero() {
                let ids = missing.into_iter().map(|i| self.ids[i]);
                return Err(ThreadsError::NoAnswer(ids.collect()));
            }
            let (next, result) = self
                .phase_changed
                .wait_timeout(state, left.min(REPEAT))
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
            if result.timed_out() && phase != Phase::Running {
                missing.iter().for_each(|&i| self.stops[i].request());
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
                    self.outside[index].begin();
                    state.have_begun[index] = true;
                    self.phase_changed.notify_all();
                    return true;
                }
                Goal::Pause => {
                    state.tell_pause();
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

/// How long to wait until the next look, which is 0 after the deadline.
fn time_left(deadline: Option<Instant>) -> Duration {
    deadline.map_or(REPEAT, |d| d.saturating_duration_since(Instant::now()))
}

/// Ends all vCPUs when one has ended, also when a device panicked.
struct EndOthers(Arc<Shared>);

impl Drop for EndOthers {
    fn drop(&mut self) {
        on_panic::record_if_panicking();
        self.0.set_goal(Goal::End);
    }
}

/// Reports the end of a thread. Afterwards, the thread does nothing that can take long.
struct ReportEnd {
    shared: Arc<Shared>,
    index: usize,
}

impl Drop for ReportEnd {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.phases[self.index] = Phase::Ended;
        // Whoever waits for the result must not wait any longer.
        state.work[self.index] = None;
        drop(state);
        self.shared.phase_changed.notify_all();
    }
}

/// The system calls of the thread of a vCPU. It also runs the devices when the guest accesses
/// them, and reads the state of the vCPU.
fn allowed() -> Allowed {
    /// From `linux/kvm.h`.
    const fn read<T>(number: u32) -> libc::Ioctl {
        libc::_IOR::<T>(KVMIO, number)
    }
    /// `KVM_GET_NESTED_STATE` and `KVM_GET_MSRS`.
    const fn read_as_asked<T>(number: u32) -> libc::Ioctl {
        libc::_IOWR::<T>(KVMIO, number)
    }
    let mut allowed = Allowed::common();
    for operation in [
        // Every pause.
        libc::_IO(KVMIO, 0xad), // KVM_KVMCLOCK_CTRL
        // The report about a vCPU that cannot continue.
        read::<kvm_regs>(0x81),  // KVM_GET_REGS
        read::<kvm_sregs>(0x83), // KVM_GET_SREGS
        // The other parts of the state of a vCPU. A restore writes them on another thread.
        libc::_IO(KVMIO, 0x03), // KVM_CHECK_EXTENSION
        read_as_asked::<kvm_msrs>(0x88),
        read::<kvm_lapic_state>(0x8e), // KVM_GET_LAPIC
        read::<kvm_mp_state>(0x98),    // KVM_GET_MP_STATE
        read::<kvm_vcpu_events>(0x9f), // KVM_GET_VCPU_EVENTS
        read::<kvm_debugregs>(0xa1),   // KVM_GET_DEBUGREGS
        read::<kvm_xcrs>(0xa6),        // KVM_GET_XCRS
        read_as_asked::<kvm_nested_state>(0xbe),
        read::<kvm_sregs2>(0xcc),                   // KVM_GET_SREGS2
        read::<kvm_xsave>(0xcf),                    // KVM_GET_XSAVE2
        libc::_IOW::<kvm_device_attr>(KVMIO, 0xe2), // KVM_GET_DEVICE_ATTR
    ] {
        allowed.add_operation(operation);
    }
    allowed.add_interrupts();
    // One that ends stops the others.
    allowed.add_stops();
    allowed.add_frequent_operation(libc::_IO(KVMIO, 0x80)); // KVM_RUN
    allowed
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
    /// The vCPUs with these IDs did not answer in time, for example because a device
    /// blocks them.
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
    /// The thread of the vCPU with this ID panicked, which is an error of the VMM.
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

/// Not all threads have ended in time. Those that are left still use the VM.
#[derive(Debug)]
pub struct NotEnded {
    /// The IDs of the vCPUs whose threads are left, for example because a device blocks them.
    pub vcpus: Vec<u32>,
    /// Why others have ended, as in [`Ended::failures`].
    pub failures: Vec<Failure>,
    /// Why the VM had to end, if that was a fault of its UEFI variables. Only the machine knows this.
    pub variables: Option<VariablesFault>,
}

impl fmt::Display for NotEnded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        ThreadsError::NoAnswer(self.vcpus.clone()).fmt(f)?;
        self.failures.iter().try_for_each(|e| write!(f, "\n{e}"))
    }
}

impl std::error::Error for NotEnded {}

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
///
/// If the host refuses to send a signal to a vCPU, the request is repeated until the vCPU
/// answers. The method that waits does this. While none does,
/// [`Control::run`](crate::control::Control::run) does it for a request to end.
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
    ///
    /// The threads can only make the system calls that they need (seccomp). This includes the
    /// devices on `bus`: a guest access may use locks, channels and interrupts there. Any other
    /// system call, such as a write to a file, ends the process with the signal SIGSYS.
    pub fn new(
        vcpus: Vec<Vcpu>,
        bus: Arc<dyn Bus + Send + Sync>,
        control: ControlHandle,
    ) -> Result<Self, VmError> {
        Self::continued(vcpus, bus, control, StopTime::default())
    }

    /// As [`Self::new`], for vCPUs that may have run before in another VM.
    pub(crate) fn continued(
        vcpus: Vec<Vcpu>,
        bus: Arc<dyn Bus + Send + Sync>,
        control: ControlHandle,
        stop_time: StopTime,
    ) -> Result<Self, VmError> {
        let shared = Arc::new(Shared {
            failures: Arc::default(),
            state: Mutex::new(State {
                goal: Goal::Pause,
                has_started: false,
                phases: vec![Phase::Paused; vcpus.len()],
                have_begun: vec![false; vcpus.len()],
                work: vec![None; vcpus.len()],
                tells_pause: false,
                stop_time,
                control: Some(control.clone()),
            }),
            goal_changed: Condvar::new(),
            phase_changed: Condvar::new(),
            stops: vcpus.iter().map(Vcpu::stop_handle).collect(),
            outside: vcpus.iter().map(Vcpu::outside).collect(),
            ids: vcpus.iter().map(Vcpu::id).collect(),
            working: Mutex::new(()),
        });
        let mut threads = Self {
            shared,
            threads: Vec::with_capacity(vcpus.len()),
        };
        for (index, vcpu) in vcpus.into_iter().enumerate() {
            let shared = Arc::clone(&threads.shared);
            let (bus, control) = (Arc::clone(&bus), control.clone());
            let name = format!("vcpu-{}", vcpu.id());
            let thread = seccomp::spawn(&name, allowed(), move || {
                // Dropped in the reverse order. Dropping the last reference to a
                // device can take long. The time limit of the owner includes that,
                // and the control thread does not wait for it.
                let end = ReportEnd { shared, index };
                let bus = bus;
                let control = control;
                let failure = Failure::Panicked(vcpu.id()).to_string();
                let failures = Arc::clone(&end.shared.failures);
                on_panic::set(move || failures.add(failure));
                let _others = EndOthers(Arc::clone(&end.shared));
                let (vcpu, result) = run_vcpu(vcpu, index, &end.shared, &*bus, &control);
                if let Err(e) = &result
                    && e.reason != ExitReason::TripleFault
                {
                    // Before anybody can see that this vCPU ends.
                    end.shared.failures.add_exit(e);
                }
                (vcpu, result)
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

    /// Lets other threads control the vCPUs. It keeps the VM alive.
    pub(crate) fn handle(&self) -> ThreadsHandle {
        ThreadsHandle(Arc::clone(&self.shared))
    }

    pub(crate) fn failures(&self) -> Arc<Failures> {
        Arc::clone(&self.shared.failures)
    }

    /// Lets all vCPUs run. Returns when all of them have left the pause.
    pub fn resume(&mut self, timeout: Duration) -> Result<(), ThreadsError> {
        self.shared.set_goal(Goal::Run);
        // Without a deadline if it is too far away for the clock.
        let deadline = Instant::now().checked_add(timeout);
        self.shared.wait_for(Phase::Running, deadline)
    }

    /// Stops all vCPUs. When this returns, none of them has a pending access, and all
    /// changes that they asked for are done. A vCPU that waits for the I/O of a device
    /// therefore does not answer before that is finished (S-E7).
    ///
    /// The vCPUs stay paused until [`Self::resume`], also if the result is dropped. After
    /// [`ThreadsError::NoAnswer`] the request is still valid, so the owner can wait again
    /// with another call, resume, or end.
    pub fn pause(&mut self, timeout: Duration) -> Result<Paused<'_>, ThreadsError> {
        let deadline = Instant::now().checked_add(timeout);
        self.shared.set_goal(Goal::Pause);
        self.shared.wait_for(Phase::Paused, deadline)?;
        Ok(Paused(&self.shared))
    }

    /// Ends all threads, whatever the vCPUs are doing.
    ///
    /// After an error, the threads that are left were asked to end, but nobody repeats that.
    /// The process should end soon.
    pub fn end(mut self, timeout: Duration) -> Result<Ended, NotEnded> {
        self.shared.set_goal(Goal::End);
        // The phases tell the result too, and a thread can end just after the deadline.
        let deadline = Instant::now().checked_add(timeout);
        let _ = self.shared.wait_for(Phase::Ended, deadline);
        let phases = self.shared.lock().phases.clone();
        let mut left = Vec::new();
        let mut ended = Ended {
            vcpus: Vec::with_capacity(self.threads.len()),
            failures: Vec::new(),
        };
        let threads = std::mem::take(&mut self.threads);
        for ((&id, phase), thread) in self.shared.ids.iter().zip(phases).zip(threads) {
            if phase != Phase::Ended {
                left.push(id);
                continue;
            }
            match thread.join() {
                Ok((vcpu, result)) => {
                    ended.vcpus.push(vcpu);
                    ended.failures.extend(result.err().map(Failure::Abnormal));
                }
                Err(_) => ended.failures.push(Failure::Panicked(id)),
            }
        }
        keep_causes(&mut ended.failures, |failure| match failure {
            Failure::Abnormal(e) => Some(&e.reason),
            Failure::Panicked(_) => None,
        });
        if !left.is_empty() {
            return Err(NotEnded {
                vcpus: left,
                failures: ended.failures,
                variables: None,
            });
        }
        Ok(ended)
    }
}

/// Controls the vCPUs of a [`VcpuThreads`] from any thread. Only the functions whose names say
/// so wait, and these must not be called on the control thread.
///
/// The threads do not count who has asked for a pause. The callers have to agree on that.
#[derive(Clone)]
pub(crate) struct ThreadsHandle(Arc<Shared>);

impl ThreadsHandle {
    /// Asks all vCPUs to end. The owner still has to call [`VcpuThreads::end`].
    pub(crate) fn end(&self) {
        self.0.set_goal(Goal::End);
    }

    /// Whether the vCPUs have to end, for any reason.
    pub(crate) fn is_ending(&self) -> bool {
        self.0.lock().goal == Goal::End
    }

    /// Whether the vCPUs were asked to pause.
    #[cfg(test)]
    pub(crate) fn has_to_pause(&self) -> bool {
        self.0.lock().goal == Goal::Pause
    }

    /// Asks all vCPUs to pause.
    pub(crate) fn pause(&self) {
        self.0.set_goal(Goal::Pause);
    }

    /// Asks all vCPUs to pause, and lets the control thread know when they are paused
    /// ([`Control::on_disk_pause`](crate::control::Control::on_disk_pause)), unless somebody lets them
    /// run before that.
    pub(crate) fn pause_and_tell(&self) {
        self.pause();
        let mut state = self.0.lock();
        state.tells_pause = true;
        // They can be paused already.
        state.tell_pause();
    }

    /// Lets all vCPUs run.
    pub(crate) fn run(&self) {
        self.0.set_goal(Goal::Run);
    }

    /// The time that a pause at this moment would find.
    #[cfg(test)]
    pub(crate) fn stop_time(&self) -> Duration {
        let now = Instant::now();
        self.0.stop_time_of_pause(&self.0.lock(), now).at(now)
    }

    /// As if the VM had been paused for longer.
    #[cfg(test)]
    pub(crate) fn lengthen_stop(&self, by: Duration) {
        self.0.lock().stop_time.lengthen(by);
    }

    /// See [`Outside::delay_begin`].
    #[cfg(test)]
    pub(crate) fn delay_begin(&self, by: Duration) {
        self.0.outside.iter().for_each(|o| o.delay_begin(by));
    }

    /// Whether the vCPUs were ever allowed to run. If not, the guest has executed nothing. After
    /// the end of the vCPUs, this does not change any more.
    pub(crate) fn has_started(&self) -> bool {
        self.0.lock().has_started
    }

    /// Whether all vCPUs are paused, and stay so until somebody changes that.
    pub(crate) fn is_paused(&self) -> bool {
        self.0.lock().is_paused()
    }

    /// The proof that all vCPUs are paused, if they are. Unlike [`VcpuThreads::pause`], this does
    /// not prevent that somebody else lets them run, so the caller has to.
    pub(crate) fn paused(&self) -> Option<Paused<'_>> {
        self.is_paused().then_some(Paused(&self.0))
    }

    /// Waits until all vCPUs are paused.
    pub(crate) fn wait_until_paused(&self, deadline: Option<Instant>) -> Result<(), ThreadsError> {
        self.0.wait_for(Phase::Paused, deadline)
    }

    /// Waits until the control thread has handled everything that vCPUs and devices have sent
    /// to it until now (S-L1). The error is `Disconnected` if the vCPUs have to end.
    pub(crate) fn wait_for_control(
        &self,
        deadline: Option<Instant>,
    ) -> Result<(), RecvTimeoutError> {
        let answer = match &self.0.lock().control {
            Some(control) => control.ask_for_answer(),
            None => return Err(RecvTimeoutError::Disconnected),
        };
        loop {
            let left = time_left(deadline);
            match answer.recv_timeout(left.min(REPEAT)) {
                // The control thread can be blocked, and then does not end soon.
                Err(RecvTimeoutError::Timeout) if self.is_ending() => {
                    return Err(RecvTimeoutError::Disconnected);
                }
                Err(RecvTimeoutError::Timeout) if !left.is_zero() => {}
                result => return result,
            }
        }
    }

    /// Waits until all vCPUs have left the pause, or have to pause again.
    pub(crate) fn wait_until_running(&self, deadline: Option<Instant>) -> Result<(), ThreadsError> {
        self.0.wait_for(Phase::Running, deadline)
    }

    /// Lets the control thread send an event, before it handles anything that a vCPU asks for
    /// later. Nothing happens if the vCPUs have to end.
    pub(crate) fn send_event(&self, event: Event) {
        if let Some(control) = &self.0.lock().control {
            control.send_event(event);
        }
    }

    /// See [`ControlHandle::report_variables_note`].
    pub(crate) fn report_variables_note(&self) {
        if let Some(control) = &self.0.lock().control {
            control.report_variables_note();
        }
    }

    /// Asks the control thread for this change, as a vCPU does after an access.
    #[cfg(test)]
    pub(crate) fn request_for_test(&self, change: crate::bus::ConfigChange) {
        let control = self.0.lock().control.clone();
        let _ = control.expect("the vCPUs do not end").request(change);
    }

    /// See [`ControlHandle::send_for_test`].
    #[cfg(test)]
    pub(crate) fn send_for_test(&self, change: crate::bus::ConfigChange) {
        let control = self.0.lock().control.clone();
        control.expect("the vCPUs do not end").send_for_test(change);
    }

    /// See [`ControlHandle::look_at_device_changes`].
    pub(crate) fn look_at_device_changes(&self) {
        if let Some(control) = &self.0.lock().control {
            control.look_at_device_changes();
        }
    }

    /// Asks the process that keeps the UEFI variables to use this generation. The answer is a notice for
    /// the machine. If the vCPUs have to end, nobody is asked, and the result is false.
    pub(crate) fn activate_variables(
        &self,
        generation: Generation,
    ) -> Result<bool, VariablesFault> {
        match &self.0.lock().control {
            Some(control) => control.activate_variables(generation).map(|()| true),
            None => Ok(false),
        }
    }

    /// All vCPUs have to end, because the UEFI variables have failed. This sends no signals: the
    /// owner of the control thread ends the vCPUs.
    pub(crate) fn variables_have_failed(&self, fault: VariablesFault) {
        if let Some(control) = &self.0.lock().control {
            control.variables_have_failed(fault);
        }
    }

    /// To repeat the request later, beginning now.
    pub(crate) fn repeated(&self) -> RepeatedEnd {
        RepeatedEnd {
            threads: Arc::downgrade(&self.0),
            next: Instant::now(),
        }
    }

    /// Why the host refused to send a signal to one of the vCPUs, if that ever happened.
    pub(crate) fn signal_error(&self) -> Option<io::Error> {
        self.0.stops.iter().find_map(StopHandle::signal_error)
    }

    #[cfg(test)]
    pub(crate) fn set_signal_error_for_test(&self, error: libc::c_int) {
        self.0.stops[0].set_signal_error_for_test(error);
    }
}

/// Repeats the request to end for the threads that are left after [`NotEnded`]. This keeps
/// nothing alive.
#[derive(Debug)]
pub(crate) struct RepeatedEnd {
    threads: Weak<Shared>,
    next: Instant,
}

impl RepeatedEnd {
    /// Asks them again, but not more often than all waits do.
    pub(crate) fn repeat(&mut self, now: Instant) {
        if now >= self.next {
            self.next = now + REPEAT;
            if let Some(threads) = self.threads.upgrade() {
                threads.request_stops();
            }
        }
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
    /// How long the guest has been stopped, with what a restored one had missed before.
    pub(crate) fn stopped(&self) -> Duration {
        self.0.lock().stop_time.at(Instant::now())
    }

    /// Calls `f` for every vCPU on its own thread, all at the same time. Returns the
    /// results in the order of the IDs, or `None` if a call panicked, which ends the VM.
    ///
    /// `f` can only make the system calls of these threads, see [`VcpuThreads::new`].
    ///
    /// If several threads call this, one waits for the other.
    pub fn on_each<T: Send + 'static>(
        &self,
        f: impl Fn(&Vcpu) -> T + Send + Sync + 'static,
    ) -> Option<Vec<T>> {
        let working = self.0.working.lock();
        let _working = working.unwrap_or_else(PoisonError::into_inner);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::Evaluate;
    use crate::lists;

    #[test]
    fn the_list_is_known() {
        lists::check("vcpu-N", &allowed(), &[]);
    }

    /// The numbers are those that `strace` shows. The tests of a paused VM need all of them.
    #[test]
    fn the_thread_of_a_vcpu_can_run_and_read_it_and_nothing_else() {
        let allowed = allowed();
        let expected = [
            0xae03,      // KVM_CHECK_EXTENSION
            0x4008_ae6a, // KVM_SET_GSI_ROUTING
            0xae80,      // KVM_RUN
            0x8090_ae81, // KVM_GET_REGS
            0x8138_ae83, // KVM_GET_SREGS
            0xc008_ae88, // KVM_GET_MSRS
            0x8400_ae8e, // KVM_GET_LAPIC
            0x8004_ae98, // KVM_GET_MP_STATE
            0x8040_ae9f, // KVM_GET_VCPU_EVENTS
            0x8080_aea1, // KVM_GET_DEBUGREGS
            0x4020_aea5, // KVM_SIGNAL_MSI
            0x8188_aea6, // KVM_GET_XCRS
            0xaead,      // KVM_KVMCLOCK_CTRL
            0xc080_aebe, // KVM_GET_NESTED_STATE
            0x8140_aecc, // KVM_GET_SREGS2
            0x9000_aecf, // KVM_GET_XSAVE2
            0x4018_aee2, // KVM_GET_DEVICE_ATTR
        ];
        // All numbers that can belong to KVM.
        for direction in 0..4_u64 {
            for size in 0..0x2000 {
                for operation in 0..0x100 {
                    let number = direction << 30 | size << 16 | 0xae00 | operation;
                    let is_expected = expected.contains(&number);
                    // This is slow, so most others are left out.
                    if is_expected || (size % 0x111 == 0 && operation % 3 == 0) {
                        let permits = allowed.permits(libc::SYS_ioctl, [7, number]);
                        assert_eq!(permits, is_expected, "{number:#x}");
                    }
                }
            }
        }
        for number in [
            0xae01,      // KVM_CREATE_VM
            0xae41,      // KVM_CREATE_VCPU
            0x4020_ae46, // KVM_SET_USER_MEMORY_REGION
            0x4040_ae79, // KVM_IOEVENTFD
            0x4090_ae82, // KVM_SET_REGS
            0x4008_ae89, // KVM_SET_MSRS
            0x4018_aee1, // KVM_SET_DEVICE_ATTR
        ] {
            assert!(
                !allowed.permits(libc::SYS_ioctl, [7, number]),
                "{number:#x}"
            );
        }
        for call in [
            libc::SYS_memfd_create,
            libc::SYS_eventfd2,
            libc::SYS_read,
            libc::SYS_exit_group,
        ] {
            assert!(!allowed.permits(call, []), "{call}");
        }
    }

    #[test]
    fn the_text_has_the_cause_of_the_failures() {
        let exit = |vcpu, reason| {
            let source = kvm_ioctls::Error::new(libc::EIO);
            let operation = "read the general registers";
            AbnormalExit {
                vcpu,
                reason,
                registers: Err(VmError::Kvm { operation, source }),
            }
        };
        let follows = || ExitReason::RunFailed(kvm_ioctls::Error::new(libc::EIO));
        let failures = Failures::default();
        failures.add_exit(&exit(0, follows()));
        assert!(failures.text().unwrap().contains("vCPU 0"));
        let cause = exit(1, ExitReason::SmiWithoutSmm);
        failures.add_exit(&cause);
        failures.add_exit(&exit(2, follows()));
        assert_eq!(failures.text(), Some(cause.to_string()));
    }
}
