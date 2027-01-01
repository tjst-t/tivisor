//! Saves and restores a machine again and again while interrupts are on their way (S-L1, S-L2).
//!
//! The usual tests are short. The long ones are ignored, and these variables choose how long they
//! are and which sequence they repeat:
//!
//! ```text
//! TIVISOR_STRESS_MOVES=10000 TIVISOR_STRESS_SECONDS=3600 TIVISOR_STRESS_SEED=1 \
//!     cargo test --release --test save_restore_stress -- --ignored --nocapture
//! ```
//!
//! The seed gives the same sequence of operations. The requests of the devices can come in another
//! order, because it depends on the host which vCPU asks first.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use kvm_bindings::KVM_MP_STATE_HALTED;
use tivisor::clock::{ClockState, GuestTime};
use tivisor::control::{Event, ResetReason};
use tivisor::host::Host;
use tivisor::linux::Kernel;
use tivisor::machine::{
    BootSource, Config, End, Machine, MachineError, MachineHandle, SavedVm, VmState,
};
use tivisor::save::{SaveError, SaveFiles};
use tivisor::saved::SavedState;
use tivisor::topology::Topology;
use tivisor::vcpu_state::TimerMode;
use tivisor::vmgenid::OnRestore;

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/busy_linux.rs"]
mod busy_linux;
#[path = "common/linux_events.rs"]
mod linux_events;
#[path = "common/ram_file.rs"]
mod ram_file;
#[path = "common/remote.rs"]
mod remote;
#[path = "common/saved_clocks.rs"]
mod saved_clocks;
#[path = "common/standstill.rs"]
mod standstill;
#[path = "common/stress_guest.rs"]
mod stress_guest;
#[path = "common/stress_linux.rs"]
mod stress_linux;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/wait.rs"]
mod wait;
use busy_linux::{Files, assert_no_problems, text};
use remote::{Output, TIMEOUT};
use saved_clocks::SavedClocks;
use stress_guest::{Board, Counts, HostTime, PERIOD, Random, Saved, VCPUS};
use stress_linux::{Listener, Told};

const RAM: u64 = 32 << 20;

/// A number from the environment.
fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |value| {
        value.parse().unwrap_or_else(|e| panic!("{name}: {e}"))
    })
}

/// The seed, which is another one each time unless somebody has chosen it.
fn seed() -> u64 {
    let time = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos() as u64;
    setting("TIVISOR_STRESS_SEED", time % 1_000_000_007)
}

fn host() -> Host {
    Host::open().expect("these tests need a host that passes `tivisor check`")
}

/// Interrupts that were on their way when the VM was saved.
#[derive(Debug, Default)]
struct InFlight {
    saves: usize,
    /// The saves with at least one.
    hits: usize,
    kinds: BTreeMap<&'static str, usize>,
}

impl InFlight {
    fn add(&mut self, state: &SavedState) {
        let mut hit = false;
        let mut add = |name, count| {
            *self.kinds.entry(name).or_default() += count;
            hit |= count > 0 && ![HALTED, TIMER_RUNS, ADDED].contains(&name);
        };
        let pins = &state.contents.ioapic.pins;
        add("Remote IRR", pins.iter().filter(|p| p.remote_irr).count());
        for vcpu in &state.contents.vcpus {
            let count = |has: &dyn Fn(u8) -> bool| (0x20..=255).filter(|&v| has(v)).count();
            add("requested", count(&|v| vcpu.lapic.is_requested(v)));
            add("in service", count(&|v| vcpu.lapic.is_in_service(v)));
            let events = &vcpu.events;
            add("being injected", events.interrupt.injected.into());
            add("NMI pending", events.nmi.pending.into());
            add("NMI being injected", events.nmi.injected.into());
            add("NMI in service", events.nmi.masked.into());
            let timer = vcpu.lapic.timer();
            let is_long = timer.mode == Some(TimerMode::OneShot) && timer.remaining > 1_000_000;
            add(TIMER_RUNS, is_long.into());
            add(ADDED, (vcpu.tsc_deadline == 1).into());
            add(HALTED, (vcpu.mp_state == KVM_MP_STATE_HALTED).into());
        }
        self.saves += 1;
        self.hits += usize::from(hit);
    }

    /// Almost every save of the small guest is one. For Linux, see [`Linux::move_to_new`].
    fn has_enough_hits(&self) -> bool {
        self.hits > 0 && 10 * self.hits >= self.saves
    }

    /// The timers of Linux are hits too. But the test presses the power button for its
    /// level-triggered interrupt, so at least one save must have hit that one.
    fn has_enough_hits_of_linux(&self) -> bool {
        self.has_enough_hits() && self.kinds.get("Remote IRR").is_some_and(|&count| count > 0)
    }

    /// Fails if the saves have hardly ever hit the moments that they are for. Without this, the
    /// test could succeed without testing anything. The limits are far below what was measured.
    fn check(&self, kinds: &[&str]) {
        assert!(self.has_enough_hits(), "too few hits: {self:?}");
        // Each of these was there in 9 % of the saves or more. A short test can miss them.
        for kind in kinds {
            let is_enough = 100 * self.kinds.get(kind).unwrap_or(&0) >= self.saves;
            assert!(self.saves < 500 || is_enough, "too few: {kind}, {self:?}");
        }
    }
}

const HALTED: &str = "vCPU halted";
/// For so long that the vCPUs run before it ends.
const TIMER_RUNS: &str = "timer with more than 1 ms left";
/// The last restore has added it, and the vCPU has not run since then.
const ADDED: &str = "added TSC deadline";
/// What a test with the small guest has to hit.
const SMALL_GUEST: [&str; 7] = [
    "Remote IRR",
    "requested",
    "in service",
    "NMI pending",
    "NMI in service",
    HALTED,
    TIMER_RUNS,
];

/// What a test has seen, for its report. It stays when the VM changes.
#[derive(Default)]
struct Record {
    in_flight: RefCell<InFlight>,
    longest_wait: Cell<Duration>,
    /// How often something arrived only after its limit. Then the host was busy, and nothing was
    /// lost.
    late: Cell<u32>,
    /// Second saves right after a restore, those of them before each vCPU has done one thing at
    /// most, and the most that the guest did before one of them.
    again: Cell<u32>,
    at_once: Cell<u32>,
    done_before_again: Cell<u64>,
    clocks: RefCell<SavedClocks>,
    /// After how many starts of the VM and resets there was a save, and whether there was none since the
    /// last one.
    starts: Cell<u32>,
    has_started: Cell<bool>,
    /// How many nanoseconds before the clocks of each save the guest has read the TSC last. If the
    /// save loses less time than this, no test here notices it.
    unseen: RefCell<Vec<u64>>,
    /// The timers that ran at the last save, and whether a restore has continued from it. The save
    /// tells a little more than what was left (S-L1). Only in the restored VM, this is what they had.
    timers: RefCell<Vec<RunningTimer>>,
    was_restored: Cell<bool>,
    /// By how many nanoseconds the TSC has moved more between two saves than such a timer: those for
    /// one shot, and the periodic one.
    against_timers: RefCell<[Vec<i64>; 2]>,
    /// Those that were not compared, because the clock that KVM can use for them had another rate.
    unsteady: Cell<u32>,
}

/// A timer at the moment of a save.
#[derive(Debug, Clone, Copy)]
struct RunningTimer {
    vcpu: usize,
    /// Which one of this vCPU it is.
    number: u64,
    mode: TimerMode,
    /// The TSC at the end, or how many nanoseconds are left.
    end: i64,
    tsc: u64,
    /// Soon after the save.
    time: HostTime,
}

/// The timers count the real time after a restore has set the clocks. So if the TSC moves less, it
/// has gone back in the restore, also if the guest was still stopped then. The guest itself runs
/// about 1 ms later, and sees less. Here, KVM may count with a clock of the host that the kernel
/// makes slower. With more than 500 ppm, this is not used.
fn is_behind_timer(more: i64, passed: i64) -> bool {
    more < -1_000 - passed / 2_000
}

/// If the TSC has moved more than a timer, the timer is late. The time between the calculation of
/// what is left and the call of KVM does this. It was 5 us or more in an optimized build, and 36 us
/// or more in one without optimization. On a busy host it is longer, but not each time.
const LATE_TIMER: i64 = 50_000;

/// If so many timers for one shot are late one after the other, a short test fails. Without
/// optimization and with a load average of 120 to 180 (72 CPUs), 70 % of 2711 timers were late. The
/// longest row of them was 19, and 2 % of the groups of 12 were late as a whole. Each further one
/// makes that rarer by about 0.7, so a correct VMM should fail 3 of 100,000 times. This is not true for
/// a load average of more than 230: with 230 to 290, a row had 39.
const LATE_TIMERS: usize = 30;

/// But even the best of only [`FEW_TIMERS`] was never so late: at most 69 us in 22194 groups of
/// timers for one shot, and at most 52 us in 367 groups of periodic ones, with a load average of up to
/// 230. If each restore waits for 100 us more, the best is at 138 us or more.
const VERY_LATE_TIMER: i64 = 100_000;
const FEW_TIMERS: usize = 5;

/// Whether the timers that a short test has compared are enough to call the VMM wrong.
fn are_late(late: &[i64]) -> bool {
    let all = |limit| late.iter().all(|&late| late >= limit);
    late.len() >= LATE_TIMERS && all(LATE_TIMER) || late.len() >= FEW_TIMERS && all(VERY_LATE_TIMER)
}

/// The least, the middle and the largest of many times.
fn spread<T: Copy + Ord + fmt::Display>(nanoseconds: &[T]) -> String {
    let mut sorted = nanoseconds.to_vec();
    sorted.sort_unstable();
    let at = |percent: usize| sorted[(sorted.len() - 1) * percent / 100];
    match sorted.len() {
        0 => "never".into(),
        n => format!("{} times: {} ns, {} ns, {} ns", n, at(0), at(50), at(100)),
    }
}

impl fmt::Debug for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut text = f.debug_struct("Record");
        text.field("in_flight", &self.in_flight.borrow())
            .field("longest_wait", &self.longest_wait.get())
            .field("late", &self.late.get())
            .field("again", &self.again.get())
            .field("at_once", &self.at_once.get())
            .field("done_before_again", &self.done_before_again.get());
        // A mistake of the clocks that is smaller than this can stay unseen.
        let restores = spread(&self.clocks.borrow().uncertain);
        text.field("clocks_set_within", &format_args!("{restores}"))
            .field("clocks_compared", &self.clocks.borrow().compared)
            .field("clocks_inexact", &self.clocks.borrow().inexact)
            .field("first_clocks", &self.clocks.borrow().first)
            .field("clocks_not_known", &self.clocks.borrow().unknown)
            .field("host_time_set", &self.clocks.borrow().skipped)
            .field("largest_clock_error", &self.clocks.borrow().largest_error)
            .field(
                "largest_change_of_rate",
                &self.clocks.borrow().largest_change,
            )
            .field("timers_not_compared", &self.unsteady.get())
            .field(
                "last_read_before_save",
                &format_args!("{}", spread(&self.unseen.borrow())),
            )
            .field(
                "tsc_against_timers",
                &self.against_timers.borrow().each_ref().map(|t| spread(t)),
            )
            .finish()
    }
}

impl Record {
    /// Waits until the result is `Ok`. After the limit, it is late, and after 4 times the limit,
    /// it is lost. Also if the machine has ended.
    fn wait_for<T>(
        &self,
        vm: &Running,
        limit: Duration,
        mut result: impl FnMut() -> Result<T, String>,
    ) -> Result<T, String> {
        let start = Instant::now();
        let mut is_late = false;
        loop {
            // Before the result, which can still have come from it.
            let has_ended = vm.has_ended();
            let result = result();
            let time = start.elapsed();
            match result {
                Ok(value) => {
                    self.longest_wait.set(self.longest_wait.get().max(time));
                    if is_late {
                        println!("it was LATE, after {time:?}");
                        self.late.set(self.late.get() + 1);
                    }
                    return Ok(value);
                }
                Err(e) if has_ended => return Err(format!("the machine has ended: {e}")),
                Err(e) if time > 4 * limit => return Err(e),
                Err(e) if time > limit && !is_late => {
                    println!("not yet after {time:?}: {e}");
                    is_late = true;
                }
                Err(_) => thread::sleep(Duration::from_micros(100)),
            }
        }
    }
}

fn save(handle: &MachineHandle, files: &Files) -> Result<SavedState, SaveError> {
    let to = SaveFiles {
        state: &files.state,
        ram: &files.ram,
    };
    handle.save(&to, TIMEOUT, &|| false)?;
    Ok(SavedState::read_from_file(&files.state).unwrap())
}

/// A machine that runs, whatever its guest is.
struct Running {
    handle: MachineHandle,
    events: Receiver<Event>,
    /// `None` after it has ended.
    thread: Option<JoinHandle<Result<End, MachineError>>>,
    /// The last moment at which the clocks still stood, and the first one at which they went again.
    continued: Duration,
    /// Those of the saved state, until they are compared.
    clocks: Option<ClockState>,
    /// With what the restore has told about the error of the clocks.
    restored: Arc<OnceLock<(Duration, Duration)>>,
}

/// If the test fails, the guest must not slow down the others.
impl Drop for Running {
    fn drop(&mut self) {
        self.handle.end();
    }
}

impl Running {
    /// Starts the machine, or continues with the saved state. If it `waits`, somebody has to resume
    /// it then. The board is that of the small guest.
    fn new(
        mut config: Config,
        saved: Option<(SavedState, &Files)>,
        waits: bool,
        record: &Record,
        board: Option<&Board>,
    ) -> Self {
        let clocks = saved
            .as_ref()
            .map(|(state, _)| state.contents.clocks.clone());
        let (sender, events) = channel();
        let restored = Arc::new(OnceLock::new());
        let told = Arc::clone(&restored);
        let told_board = board.cloned();
        config.on_event = Box::new(move |_, event| {
            if let Event::Restored(restored) = &event {
                if let Some(board) = &told_board {
                    board.restored(&restored.timer_interrupts_added);
                }
                let _ = told.set((HostTime::raw(), restored.clock_error));
            }
            // The others belong to what the test does, or depend on the host.
            if !matches!(
                event,
                Event::Started { .. }
                    | Event::Restored(_)
                    | Event::NewGenerationId(_)
                    | Event::Paused
                    | Event::Resumed
                    | Event::Reset(ResetReason::Operator)
                    // Thousands of short stops add up.
                    | Event::LongStop { .. }
                    | Event::HugePagesMissing(_)
                    | Event::HugePagesUnknown(_)
            ) {
                let _ = sender.send(event);
            }
        });
        let machine = match saved {
            None => Machine::new(host(), config),
            Some((state, files)) => {
                let saved = SavedVm {
                    state,
                    ram: &files.ram,
                    // A new one would tell Linux through the interrupt of the power button.
                    generation_id: OnRestore::Keep,
                    waits,
                    time: GuestTime::Saved,
                };
                Machine::restore(host(), config, saved, &|| false)
            }
        };
        let mut machine = machine.unwrap();
        let handle = machine.handle();
        if let Some(board) = board.filter(|_| clocks.is_some()) {
            board.clocks_are_still_stopped();
        }
        let continued = HostTime::raw();
        let thread = thread::spawn(move || machine.run());
        // Until the vCPUs run, it refuses to be saved.
        let start = Instant::now();
        while !waits && !handle.status().has_started {
            assert!(
                start.elapsed() < 4 * TIMEOUT && !thread.is_finished(),
                "the machine does not run: {:?}",
                handle.status()
            );
            thread::yield_now();
        }
        let mut running = Self {
            handle,
            events,
            thread: Some(thread),
            continued,
            clocks,
            restored,
        };
        if !waits {
            running.note_clocks(record);
        }
        running
    }

    fn save(&self, files: &Files) -> Result<SavedState, SaveError> {
        save(&self.handle, files)
    }

    /// The registers and the interrupts, for the message of a failure.
    fn describe(&self, progress: impl Fn() -> String) -> String {
        let save = || {
            let state = self.save(&Files::in_memory());
            let state = state.map_err(|e| e.to_string())?.contents;
            let mut text = format!("{:x?}\n{:?}\n", state.ioapic, state.clocks);
            for vcpu in &state.vcpus {
                text += &format!("vCPU {}: TSC deadline {:#x}\n", vcpu.id, vcpu.tsc_deadline);
                text += &format!("{:x?}\n{:x?}\n", vcpu.lapic, vcpu.events);
            }
            Ok((state.vcpus, text))
        };
        standstill::examine(&self.handle, save, progress)
    }

    fn has_ended(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    fn pause(&self) {
        self.handle.pause(TIMEOUT).unwrap();
    }

    fn resume(&self) {
        self.handle.resume(TIMEOUT).unwrap();
    }

    /// Lets a restored VM continue that waits.
    fn continue_restored(&mut self, record: &Record, board: &Board) {
        board.clocks_are_still_stopped();
        self.continued = HostTime::raw();
        self.resume();
        self.note_clocks(record);
    }

    /// If the VM is a restored one, the clocks of the next save are compared with those that it got.
    fn note_clocks(&mut self, record: &Record) {
        let mut known = record.clocks.borrow_mut();
        match self.clocks.take() {
            None => known.forget(),
            Some(clocks) => {
                let (time, error) = *self.restored.get().expect("the VM has told it");
                known.restored(&clocks, self.continued, time, error);
            }
        }
    }

    fn end(mut self) {
        self.handle.end();
        let thread = self.thread.take().unwrap();
        assert_eq!(wait::join(thread, TIMEOUT).unwrap(), End::Requested);
        assert_eq!(self.events.try_iter().collect::<Vec<_>>(), []);
    }
}

/// The small guest.
struct Small {
    board: Board,
    record: Rc<Record>,
    vm: Running,
}

impl Small {
    fn new(
        board: &Board,
        record: &Rc<Record>,
        saved: Option<(SavedState, &Files)>,
        waits: bool,
    ) -> Self {
        let boot = BootSource::Kernel(Kernel::new(stress_guest::image()));
        let topology = Topology::one_package(VCPUS as u32);
        let mut config = Config::new(topology, RAM, boot, Duration::ZERO);
        // Only the first VM of a machine continues. After a reset, the guest starts.
        let mut state = saved.as_ref().map(|(state, _)| Saved::from(state));
        let devices = board.clone();
        config.add_devices = Box::new(move |vm, _, editor| {
            devices.attach(vm, editor, state.take())?;
            Ok(())
        });
        if saved.is_none() {
            record.has_started.set(true);
        }
        Self {
            board: board.clone(),
            record: record.clone(),
            vm: Running::new(config, saved, waits, record, Some(board)),
        }
    }

    /// Fails with everything that is known.
    fn fail(&self, what: &str) -> ! {
        // The description can let time pass.
        let counts = self.board.counts();
        // The examination can fail, too.
        println!("{what}\n{counts}\n{counts:?}");
        let progress = || self.board.counts().to_string();
        panic!("{what}\n{}", self.vm.describe(progress));
    }

    /// Waits until every interrupt has arrived this often since `before`.
    fn wait_for_progress(&self, before: &Counts, times: u64) -> Counts {
        let result = self.record.wait_for(&self.vm, TIMEOUT, || {
            let now = self.board.counts();
            now.check();
            if now.starts != before.starts {
                self.fail("the guest has started again");
            }
            match now.standing(before, times) {
                None => Ok(now),
                Some(standing) => Err(standing),
            }
        });
        result.unwrap_or_else(|e| self.fail(&format!("{e} does not go on")))
    }

    fn save(&self, files: &Files) -> SavedState {
        let began = HostTime::now();
        let result = self.vm.save(files);
        let now = HostTime::now();
        let state = result.unwrap_or_else(|e| self.fail(&e.to_string()));
        self.check_save(&state, files, began, now);
        state
    }

    /// Compares the clocks with those of the last save or restore, and with what the guest has read.
    fn check_save(&self, state: &SavedState, files: &Files, began: HostTime, now: HostTime) {
        let clocks = &state.contents.clocks;
        let result = self.record.clocks.borrow_mut().saved(clocks, began, now);
        result.unwrap_or_else(|e| self.fail(&e));
        let is_first = self.record.has_started.take();
        let starts = self.record.starts.get() + u32::from(is_first);
        self.record.starts.set(starts);
        let read = stress_guest::newest_tsc(&files.ram);
        let saved = *clocks.tsc.iter().min().unwrap();
        let Some(later) = saved.checked_sub(read) else {
            self.fail(&format!(
                "the TSC {saved} is saved, but the guest has read {read}"
            ));
        };
        let later = later * 1_000_000 / u64::from(clocks.host_khz);
        self.record.unseen.borrow_mut().push(later);
        self.compare_with_timers(state, now);
        self.record.in_flight.borrow_mut().add(state);
    }

    fn compare_with_timers(&self, state: &SavedState, time: HostTime) {
        let was_restored = self.record.was_restored.take();
        let clocks = &state.contents.clocks;
        let mut timers = Vec::new();
        let running = self.board.counts().running_timers();
        for (vcpu, number) in running.into_iter().enumerate() {
            let timer = state.contents.vcpus[vcpu].lapic.timer();
            let (Some(number), Some(mode)) = (number, timer.mode) else {
                continue;
            };
            let end = match mode {
                TimerMode::TscDeadline => state.contents.vcpus[vcpu].tsc_deadline as i64,
                TimerMode::OneShot | TimerMode::Periodic => timer.remaining.into(),
            };
            // It can have ended, and its interrupt has not arrived.
            if end <= 1 {
                continue;
            }
            let new = RunningTimer {
                vcpu,
                number,
                mode,
                end,
                tsc: clocks.tsc[vcpu],
                time,
            };
            timers.push(new);
            let known = self.record.timers.borrow();
            let is_same = |t: &&RunningTimer| (t.vcpu, t.number) == (vcpu, number);
            if let Some(old) = known.iter().find(is_same).filter(|_| was_restored) {
                self.compare_timer(old, &new, clocks.host_khz);
            }
        }
        *self.record.timers.borrow_mut() = timers;
    }

    fn compare_timer(&self, old: &RunningTimer, new: &RunningTimer, khz: u32) {
        let ticks = i128::from(new.tsc) - i128::from(old.tsc);
        let passed = (ticks * 1_000_000 / i128::from(khz)) as i64;
        let more = passed - (old.end - new.end);
        let (more, kind) = match new.mode {
            TimerMode::TscDeadline => {
                if old.end != new.end {
                    self.fail(&format!("the deadline has changed: {old:?}, {new:?}"));
                }
                return;
            }
            TimerMode::OneShot => (more, 0),
            // After more than a period, the vCPU can have missed one, and then KVM may start the next
            // one at another time. Here, one has ended at most.
            TimerMode::Periodic => {
                let period = PERIOD as i64;
                if passed > period {
                    return;
                }
                let more = more.rem_euclid(period);
                let is_early = more > period * 5 / 6;
                (if is_early { more - period } else { more }, 1)
            }
        };
        let is_behind = is_behind_timer(more, passed);
        // The rate can also have changed only at the end of the time.
        let is_steady =
            new.time.is_steady_since(&old.time) && (!is_behind || new.time.was_steady_until_now());
        if !is_steady {
            self.record.unsteady.set(self.record.unsteady.get() + 1);
            return;
        }
        if is_behind {
            self.fail(&format!(
                "the TSC is {} ns behind a timer: {old:?}, {new:?}",
                -more
            ));
        }
        self.record.against_timers.borrow_mut()[kind].push(more);
    }

    /// The VM has got another one after a reset.
    fn forget_clocks(&self) {
        self.record.clocks.borrow_mut().forget();
        self.record.has_started.set(true);
        self.record.timers.borrow_mut().clear();
    }

    /// Waits until everything has arrived, and that nothing else comes.
    fn settle(&self) {
        self.board.set_quiet(true);
        let result = self.record.wait_for(&self.vm, TIMEOUT, || {
            let counts = self.board.counts();
            counts.check();
            let is_idle = counts.is_idle();
            is_idle.then_some(()).ok_or("not idle".to_string())
        });
        result.unwrap_or_else(|_| self.fail("something was lost"));
        // An additional one has no other sign than that it comes.
        thread::sleep(Duration::from_millis(100));
        self.board.counts().check();
        self.board.set_quiet(false);
    }
}

/// Waits for up to 300 us.
fn wait_a_moment(random: &mut Random) {
    wait_for(random.below(300_000));
}

fn wait_for(nanoseconds: u64) {
    let end = Instant::now() + Duration::from_nanos(nanoseconds);
    while Instant::now() < end {
        std::hint::spin_loop();
    }
}

/// What happens between two moments at which everything goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Nothing. If this fails, the mistake is not in the save or the restore.
    Nothing,
    /// The vCPUs stop, and continue in the same VM.
    Pause,
    /// A new machine continues with the saved state.
    Move,
}

/// With at least so many saves without a pause, one of them has to hit the interrupt of the power button.
const DIRECT_SAVES: u32 = 100;

fn repeat(step: Step, xapic: bool, times: u64, seed: u64) {
    println!("{step:?}, xAPIC mode: {xapic}, {times} times, seed {seed}");
    let start = Instant::now();
    let mut random = Random::new(seed);
    let board = Board::new(random.next(), xapic);
    let files = Files::in_memory();
    let record = Rc::default();
    let mut guest = Small::new(&board, &record, None, false);
    let mut counts = guest.wait_for_progress(&Counts::new(1), 1);
    // On a busy host, a short test can have too few timers for a verdict. It then goes on.
    let is_short = times < 500;
    let needs_timers = |number| {
        let timers = record.against_timers.borrow();
        let is_known =
            timers[0].len() >= LATE_TIMERS || timers[0].iter().any(|&late| late < LATE_TIMER);
        let is_over = number >= 10 * times || start.elapsed() >= Duration::from_secs(60);
        step == Step::Move && is_short && !is_known && !is_over
    };
    let mut number = 0;
    while number < times || needs_timers(number) {
        number += 1;
        wait_a_moment(&mut random);
        match step {
            Step::Nothing => {}
            Step::Pause => {
                guest.vm.pause();
                guest.vm.resume();
            }
            Step::Move => {
                if number % 2 == 0 {
                    guest.move_twice(&files);
                } else {
                    guest.moved(&files, false);
                }
            }
        }
        counts = guest.wait_for_progress(&counts, 1);
        if number % 500 == 0 {
            println!("{number} after {:?}\n{counts}", start.elapsed());
        }
    }
    guest.settle();
    guest.vm.end();
    println!(
        "{step:?}, xAPIC mode: {xapic}, seed {seed}: {number} times in {:?}\n{}\n{record:?}",
        start.elapsed(),
        board.counts()
    );
    if step == Step::Move {
        record.in_flight.borrow().check(&SMALL_GUEST);
        record.clocks.borrow().check(1);
        // A busy host can stop the test between the two, but not most of the time.
        let (again, at_once) = (record.again.get(), record.at_once.get());
        let is_enough = again < 20 || 2 * at_once >= again;
        assert!(again > 0 && is_enough, "too late: {record:?}");
        let kinds = ["for one shot", "periodic"];
        for (kind, late) in kinds.iter().zip(&*record.against_timers.borrow()) {
            assert!(is_short || late.len() >= 3, "too few timers: {record:?}");
            let is_late = late.iter().all(|&late| late >= LATE_TIMER);
            if is_late && is_short && !are_late(late) {
                let text = format!("no verdict, too few timers: {kind}, {}", spread(late));
                if *kind == "periodic" {
                    // Nearly always so. The long test sees enough of them.
                    println!("{text}");
                } else {
                    stuck::print_always(&text);
                }
            } else {
                assert!(!is_late, "each timer {kind} is late: {record:?}");
            }
        }
    }
}

/// One of the operations in a random sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operation {
    /// Stops the guest for a while.
    Pause,
    /// Saves the guest, which then continues in its VM.
    SaveAndResume,
    /// Saves a guest that is already paused, twice, and continues it.
    PauseAndSaveTwice,
    /// Continues in a new machine.
    Move,
    /// The same, but the new machine waits first.
    MoveAndWait,
    /// Saves a guest that is already paused, and continues in a new machine.
    PauseAndMove,
    Reset,
    /// A reset while the guest is paused. The next one waits until it is resumed.
    ResetWhilePaused,
    /// A reset of a guest that continues after a save. It cancels the save if it comes in time.
    ResetDuringSave,
}

const OPERATIONS: [Operation; 9] = {
    use Operation::*;
    [
        Pause,
        SaveAndResume,
        PauseAndSaveTwice,
        Move,
        MoveAndWait,
        PauseAndMove,
        Reset,
        ResetWhilePaused,
        ResetDuringSave,
    ]
};

impl Small {
    /// Waits until the guest executes something. Before that, a reset does not count, because the
    /// VM is only starting (D-8).
    fn wait_until_it_runs(&self) {
        let result = self.record.wait_for(&self.vm, TIMEOUT, || {
            let has_run = self.board.counts().done() > 0;
            has_run.then_some(()).ok_or("no round".to_string())
        });
        result.unwrap_or_else(|_| self.fail("the guest does not run after a reset"));
    }

    /// Waits until the guest is about to start again, as nothing of the last one counts then.
    fn wait_for_start(&self, starts: u64) -> Counts {
        let result = self.record.wait_for(&self.vm, TIMEOUT, || {
            let has_started = self.board.counts().starts >= starts;
            has_started.then_some(()).ok_or("no start".to_string())
        });
        result.unwrap_or_else(|_| self.fail("the guest does not start again"));
        Counts::new(starts)
    }

    /// Returns what the guest had done.
    fn moved(&mut self, files: &Files, waits: bool) -> Counts {
        let state = self.save(files);
        let counts = self.board.counts();
        self.continue_with(state, files, waits);
        counts
    }

    /// Saves the guest again as soon as it runs in the new machine. Each vCPU gets no further than
    /// to its first access.
    fn move_twice(&mut self, files: &Files) {
        let state = self.save(files);
        let done = self.board.counts().done();
        self.board.hold(true);
        // The old one ends later. That takes so long that no timer would still run.
        let old = self.replace_vm(state, files, false);
        let began = HostTime::now();
        let state = thread::scope(|scope| {
            let handle = &self.vm.handle;
            let save = scope.spawn(|| save(handle, files));
            // The save has to begin first.
            while handle.status().activity.is_none() && !save.is_finished() {
                thread::yield_now();
            }
            thread::sleep(Duration::from_millis(1));
            self.board.hold(false);
            save.join().unwrap()
        });
        let now = HostTime::now();
        let state = state.unwrap_or_else(|e| self.fail(&e.to_string()));
        self.check_save(&state, files, began, now);
        old.end();
        let record = &self.record;
        record.again.set(record.again.get() + 1);
        let done = self.board.counts().done() - done;
        let is_at_once = done <= VCPUS as u64;
        record
            .at_once
            .set(record.at_once.get() + u32::from(is_at_once));
        let most = record.done_before_again.get().max(done);
        record.done_before_again.set(most);
        self.continue_with(state, files, false);
    }

    /// Returns the old VM.
    fn replace_vm(&mut self, state: SavedState, files: &Files, waits: bool) -> Running {
        self.record.was_restored.set(true);
        let new = Self::new(&self.board, &self.record, Some((state, files)), waits);
        std::mem::replace(self, new).vm
    }

    fn continue_with(&mut self, state: SavedState, files: &Files, waits: bool) {
        self.replace_vm(state, files, waits).end();
        if waits {
            let result = self.record.wait_for(&self.vm, TIMEOUT, || {
                let is_prepared = self.vm.handle.state() == VmState::Prepared;
                is_prepared.then_some(()).ok_or("not prepared".to_string())
            });
            result.unwrap_or_else(|_| self.fail("the VM is not prepared"));
        }
    }

    /// Returns what the guest had done before it continued.
    fn perform(&mut self, operation: Operation, files: &Files, random: &mut Random) -> Counts {
        let counts = self.board.counts();
        let next = counts.starts + 1;
        use Operation::{Reset, ResetDuringSave, ResetWhilePaused};
        if matches!(operation, Reset | ResetDuringSave | ResetWhilePaused) {
            self.forget_clocks();
        }
        match operation {
            Operation::Pause => {
                self.vm.pause();
                wait_a_moment(random);
                self.vm.resume();
            }
            Operation::SaveAndResume => {
                self.save(files);
                self.vm.resume();
            }
            Operation::PauseAndSaveTwice => {
                self.vm.pause();
                self.save(files);
                self.save(files);
                self.vm.resume();
            }
            Operation::Move => {
                self.moved(files, false);
            }
            Operation::MoveAndWait => {
                self.moved(files, true);
                wait_a_moment(random);
                self.vm.continue_restored(&self.record, &self.board);
            }
            Operation::PauseAndMove => {
                self.vm.pause();
                wait_a_moment(random);
                self.moved(files, false);
            }
            Operation::Reset => {
                self.vm.handle.reset().unwrap();
                let counts = self.wait_for_start(next);
                self.wait_until_it_runs();
                return counts;
            }
            Operation::ResetWhilePaused => {
                self.vm.pause();
                self.vm.handle.reset().unwrap();
                let counts = self.wait_for_start(next);
                self.vm.resume();
                self.wait_until_it_runs();
                return counts;
            }
            Operation::ResetDuringSave => {
                let delay = Duration::from_micros(random.below(20_000));
                let handle = &self.vm.handle;
                let saved = thread::scope(|scope| {
                    let save = scope.spawn(|| save(handle, files));
                    thread::sleep(delay);
                    handle.reset().unwrap();
                    save.join().unwrap()
                });
                let counts = self.wait_for_start(next);
                match saved {
                    // The save has paused the machine.
                    Ok(_) => self.vm.resume(),
                    Err(SaveError::Reset) => {}
                    Err(e) => self.fail(&e.to_string()),
                }
                self.wait_until_it_runs();
                return counts;
            }
        }
        counts
    }
}

/// Performs random operations until one of the limits is reached.
fn perform_randomly(xapic: bool, times: u64, limit: Duration, seed: u64) {
    println!("random operations, xAPIC mode: {xapic}, seed {seed}");
    let start = Instant::now();
    let mut last_report = start;
    let mut random = Random::new(seed);
    let board = Board::new(random.next(), xapic);
    let files = Files::in_memory();
    let record = Rc::default();
    let mut guest = Small::new(&board, &record, None, false);
    let mut counts = guest.wait_for_progress(&Counts::new(1), 1);
    let mut performed = BTreeMap::<String, u64>::new();
    for number in 0..times {
        if start.elapsed() > limit {
            break;
        }
        let operation = OPERATIONS[random.below(OPERATIONS.len() as u64) as usize];
        // Often, the guest has no time to do much between two operations.
        let waits = random.below(3) != 0;
        wait_a_moment(&mut random);
        // The last line shows where a mistake was, also if the test stands still.
        println!("{number}: {operation:?}");
        let before = guest.perform(operation, &files, &mut random);
        if before.starts != counts.starts {
            counts = before;
        }
        if waits {
            counts = guest.wait_for_progress(&counts, 1);
        }
        *performed.entry(format!("{operation:?}")).or_default() += 1;
        if last_report.elapsed() > Duration::from_secs(60) {
            last_report = Instant::now();
            println!("after {:?}: {performed:?}\n{counts}", start.elapsed());
        }
    }
    counts = guest.wait_for_progress(&counts, 1);
    guest.settle();
    guest.vm.end();
    println!(
        "random operations, xAPIC mode: {xapic}, seed {seed}, {:?}: {performed:?}\nsince the last \
         reset: {counts}\n{record:?}",
        start.elapsed()
    );
    record.in_flight.borrow().check(&SMALL_GUEST);
    record.clocks.borrow().check(record.starts.get());
}

const LINUX_RAM: u64 = 256 << 20;

/// Linux with [`stress_linux`].
struct Linux {
    listener: Arc<Listener>,
    output: Output,
    parameters: &'static str,
    record: Record,
    vm: Running,
    /// How often the test has pressed the power button.
    presses: u64,
}

impl Linux {
    fn new(parameters: &'static str) -> Self {
        let (listener, output) = <(Arc<Listener>, Output)>::default();
        let config = stress_linux::config(LINUX_RAM, parameters, &output, &listener);
        let record = Record::default();
        let linux = Self {
            vm: Running::new(config, None, false, &record, None),
            listener,
            output,
            parameters,
            record,
            presses: 0,
        };
        // On a busy host, a boot can take long.
        linux.wait_for_progress(&Told::default(), 3, 5 * TIMEOUT);
        linux
    }

    /// Saves the VM, and continues in a new machine.
    ///
    /// Linux handles the interrupt of the power button in about 20 to 40 us. Without optimization,
    /// a save needs about 50 us until it begins to stop the vCPUs, and then only 18 % of the saves had
    /// an interrupt on its way. If the VM `is_paused_first`, this begins after about 20 us, and
    /// 52 % had one. In an optimized build, it was 73 % and 82 %.
    ///
    /// Returns whether the save has hit that interrupt.
    fn move_to_new(&mut self, files: &Files, is_paused_first: bool) -> bool {
        if is_paused_first {
            self.vm.pause();
        }
        let began = HostTime::now();
        let state = self.vm.save(files);
        let now = HostTime::now();
        let state = state.unwrap_or_else(|e| self.fail(&e.to_string()));
        let clocks = &state.contents.clocks;
        let result = self.record.clocks.borrow_mut().saved(clocks, began, now);
        result.unwrap_or_else(|e| self.fail(&e));
        self.record.in_flight.borrow_mut().add(&state);
        // The other interrupts of Linux are edge-triggered.
        let mut pins = state.contents.ioapic.pins.iter();
        let has_hit = pins.any(|pin| pin.remote_irr);
        let config = stress_linux::config(LINUX_RAM, self.parameters, &self.output, &self.listener);
        let new = Running::new(config, Some((state, files)), false, &self.record, None);
        std::mem::replace(&mut self.vm, new).end();
        has_hit
    }

    fn fail(&self, what: &str) -> ! {
        let told = self.listener.told();
        let output = text(&self.output, 0);
        println!("{what}\n{told:?}\n{output}");
        let progress = || self.listener.told().to_string();
        panic!("{what}\n{}", self.vm.describe(progress));
    }

    /// Waits until every process has gone on, and Linux has seen the power button.
    fn wait_for_progress(&self, before: &Told, rounds: u64, limit: Duration) -> Told {
        let result = self.record.wait_for(&self.vm, limit, || {
            let told = self.listener.told();
            told.check();
            if told.presses > self.presses {
                self.fail("the power button was pressed too often");
            }
            let mut rounds_since = told.rounds.iter().zip(before.rounds);
            if told.presses == self.presses && rounds_since.all(|(now, old)| *now >= old + rounds) {
                return Ok(told);
            }
            Err(format!("{} presses, but {told}", self.presses))
        });
        result.unwrap_or_else(|e| self.fail(&format!("something stands still: {e}")))
    }

    fn press(&mut self) {
        self.presses += 1;
        self.vm.handle.press_power_button().unwrap();
    }

    fn end(self) {
        self.vm.end();
        assert_no_problems(&text(&self.output, 0));
    }
}

/// How often a short test moves Linux at most, until enough saves have hit an interrupt. Without
/// optimization, about 16 % do. Of 100 saves, less than 10 % still hit one in 1 of 60 tests.
const MOST_LINUX_MOVES: u64 = 300;

fn repeat_with_linux(step: Step, parameters: &'static str, times: u64, seed: u64) {
    println!("{step:?}, Linux with {parameters:?}, {times} times, seed {seed}");
    let mut random = Random::new(seed);
    let files = Files::in_memory();
    let mut linux = Linux::new(parameters);
    let mut told = linux.listener.told();
    let start = Instant::now();
    // Those that were paused first, and the others: how many, and how many have hit the interrupt.
    let mut ways = [[0; 2]; 2];
    // With few moves, all of them can miss the interrupt by chance.
    // Then there are more, up to a limit: whether they are paused first, or `None` if there are enough.
    let more = |linux: &Linux, ways: &[[u32; 2]; 2]| {
        let [_, [saves, hits]] = *ways;
        if step != Step::Move {
            None
        } else if !linux.record.in_flight.borrow().has_enough_hits_of_linux() {
            // This way hits more.
            Some(true)
        } else {
            // In a short test, all of these few can miss it.
            (saves >= DIRECT_SAVES && hits == 0).then_some(false)
        }
    };
    for number in 1..=(10 * times).max(MOST_LINUX_MOVES) {
        // Usually, both ways take turns.
        let is_paused_first = if number <= times {
            number % 2 == 0
        } else if let Some(is_paused_first) = more(&linux, &ways) {
            is_paused_first
        } else {
            break;
        };
        wait_a_moment(&mut random);
        // Its interrupt is level-triggered. Linux needs some microseconds to handle it.
        linux.press();
        let most = 1 << random.below(18);
        wait_for(random.below(most));
        match step {
            Step::Nothing => {}
            Step::Pause => {
                linux.vm.pause();
                linux.vm.resume();
            }
            Step::Move => {
                let has_hit = linux.move_to_new(&files, is_paused_first);
                let way = &mut ways[usize::from(!is_paused_first)];
                way[0] += 1;
                way[1] += u32::from(has_hit);
            }
        }
        told = linux.wait_for_progress(&told, 1, TIMEOUT);
        if step == Step::Move {
            // If the end of the interrupt gets lost after a restore, the next one does not arrive. The
            // next save would hide that, because it sets Remote IRR back.
            linux.press();
            told = linux.wait_for_progress(&told, 0, TIMEOUT);
        }
        if number % 500 == 0 {
            assert_no_problems(&text(&linux.output, 0));
            println!("{number} after {:?}: {told}", start.elapsed());
        }
    }
    println!(
        "{step:?}, Linux with {parameters:?}, seed {seed}: {times} times in {:?}\n{told}\n\
         saved after a pause and without one, and how many hit the power button: {ways:?}\n{:?}",
        start.elapsed(),
        linux.record
    );
    if step == Step::Move {
        let in_flight = linux.record.in_flight.borrow();
        in_flight.check(&["Remote IRR"]);
        assert!(
            in_flight.has_enough_hits_of_linux(),
            "no save hit the power button: {in_flight:?}"
        );
        drop(in_flight);
        let [_, [saves, hits]] = ways;
        assert!(
            saves < DIRECT_SAVES || hits > 0,
            "no save without a pause hit the power button: {ways:?}"
        );
        linux.record.clocks.borrow().check(1);
    }
    linux.end();
}

const LINUX: [&str; 2] = ["clocksource=tsc", "nox2apic clocksource=kvm-clock"];

/// If this fails too, the mistake is not in the save or the restore.
#[test]
fn nothing_is_lost_without_a_save() {
    let seed = seed();
    for xapic in [false, true] {
        repeat(Step::Nothing, xapic, 30, seed);
        repeat(Step::Pause, xapic, 30, seed);
    }
}

#[test]
fn nothing_is_lost_by_a_save_and_a_restore() {
    let seed = seed();
    for xapic in [false, true] {
        repeat(Step::Move, xapic, 30, seed);
    }
}

/// Few timers are enough only if they are very late.
#[test]
fn late_timers_fail_a_short_test() {
    for (count, late, is_mistake) in [
        (30, LATE_TIMER, true),
        (29, VERY_LATE_TIMER - 1, false),
        (5, VERY_LATE_TIMER, true),
        (4, VERY_LATE_TIMER, false),
    ] {
        let mut timers = vec![late; count];
        assert_eq!(are_late(&timers), is_mistake, "{count} of {late} ns");
        timers[0] = LATE_TIMER - 1;
        assert!(!are_late(&timers), "one was in time");
    }
}

/// A reset forgets what has arrived until then, but not that something was wrong.
#[test]
fn a_mistake_before_a_reset_is_found() {
    use Operation::{Reset, ResetDuringSave, ResetWhilePaused};
    let mut random = Random::new(1);
    let files = Files::in_memory();
    for operation in [Reset, ResetDuringSave, ResetWhilePaused] {
        for name in ["WITHOUT A REQUEST", "all clocks are ahead"] {
            let board = Board::new(1, false);
            let mut guest = Small::new(&board, &Rc::default(), None, false);
            guest.wait_for_progress(&Counts::new(1), 1);
            guest.perform(operation, &files, &mut random);
            board.counts().check();
            match name {
                "WITHOUT A REQUEST" => board.add_mistake(),
                _ => board.advance_clocks(),
            }
            guest.perform(operation, &files, &mut random);
            let now = board.counts();
            let failure = std::panic::catch_unwind(|| now.check()).unwrap_err();
            let failure = failure.downcast::<String>().unwrap();
            assert!(failure.contains(name), "{failure}");
            guest.vm.end();
        }
    }
}

/// The time of a save is not known then, so the clocks cannot be compared with it.
#[test]
fn a_new_time_of_the_host_is_no_mistake() {
    let board = Board::new(1, false);
    let guest = Small::new(&board, &Rc::default(), None, false);
    guest.wait_for_progress(&Counts::new(1), 1);
    let began = HostTime::now();
    let state = guest.save(&Files::in_memory());
    // Whatever takes long after this does not matter.
    let now = HostTime::now();
    guest.vm.end();
    let clocks = &state.contents.clocks;
    let mut saved = SavedClocks::default();
    saved.saved(clocks, began, now).unwrap();
    assert_eq!((saved.first, saved.skipped), (1, 0));
    const STEP: Duration = Duration::from_secs(1);
    for real in [began.real + STEP, began.real - STEP] {
        let began = HostTime { real, ..began };
        saved.saved(clocks, began, now).unwrap();
    }
    // After the first of them, nothing is known any more.
    let counts = (saved.compared, saved.skipped, saved.first_skipped);
    assert_eq!(counts, (0, 2, 0));
    saved.saved(clocks, began, now).unwrap();
    assert_eq!((saved.compared, saved.unknown), (0, 1));
    let result = catch_unwind(AssertUnwindSafe(|| saved.check(1)));
    assert!(result.is_err(), "nothing was compared");
    // Nothing before the first save was lost either, if it is one of these.
    let mut first = SavedClocks::default();
    let real = began.real - STEP;
    first
        .saved(clocks, HostTime { real, ..began }, now)
        .unwrap();
    first.saved(clocks, began, now).unwrap();
    let counts = (
        first.first,
        first.first_skipped,
        first.skipped,
        first.unknown,
    );
    assert_eq!(counts, (0, 1, 1, 1));
    // A wrong error would hide a mistake of the clocks.
    let wrong = ClockState {
        error: 10_001,
        ..clocks.clone()
    };
    assert!(saved.saved(&wrong, began, now).is_err());
    let result = catch_unwind(AssertUnwindSafe(|| {
        saved.restored(clocks, began.raw, now.raw, Duration::from_nanos(10_001));
    }));
    assert!(result.is_err(), "the error of the restore is too large");
}

/// Something that synchronizes the time makes the clocks of the host 10 % faster or slower. The guest
/// does not notice.
#[test]
fn another_rate_of_the_host_is_no_mistake() {
    const PASSED: Duration = Duration::from_millis(50);
    let board = Board::new(1, false);
    let guest = Small::new(&board, &Rc::default(), None, false);
    guest.wait_for_progress(&Counts::new(1), 1);
    let clocks = guest.save(&Files::in_memory()).contents.clocks;
    guest.vm.end();
    let later = |clocks: &ClockState, passed: Duration, real: Duration| {
        let mut clocks = clocks.clone();
        let nanoseconds = passed.as_nanos() as u64;
        clocks.kvmclock += nanoseconds;
        clocks.pm_timer += nanoseconds;
        for tsc in &mut clocks.tsc {
            *tsc += nanoseconds * u64::from(clocks.host_khz) / 1_000_000;
        }
        clocks.real_time += real.as_nanos() as u64;
        clocks
    };
    let now = HostTime::now();
    for rate in [0.9, 1.0, 1.1] {
        let after = |raw: Duration| HostTime {
            raw: now.raw + raw,
            monotonic: now.monotonic + raw.mul_f64(rate),
            real: now.real + raw.mul_f64(rate),
        };
        assert_eq!(after(PASSED).is_steady_since(&now), rate == 1.0);
        // Each save reads the clocks in the middle. One is now, and one later. The longer it takes, the
        // less certain is its moment at another rate.
        for half in [Duration::from_millis(5), Duration::from_micros(200)] {
            let real = now.real + half.mul_f64(rate);
            let first = ClockState {
                real_time: real.as_nanos() as u64,
                error: 0,
                ..clocks.clone()
            };
            let is_exact = rate == 1.0 || half < Duration::from_millis(1);
            for (mistake, is_right) in [(0, true), (120, false)] {
                let mut saved = SavedClocks::default();
                saved
                    .saved(&first, after(Duration::ZERO), after(2 * half))
                    .unwrap();
                let passed = PASSED + Duration::from_micros(mistake);
                let second = later(&first, passed, PASSED.mul_f64(rate));
                let result = saved.saved(&second, after(PASSED), after(PASSED + 2 * half));
                let is_right = is_right || !is_exact;
                assert_eq!(result.is_ok(), is_right, "{rate} {mistake}: {result:?}");
                let counts = (saved.compared, saved.inexact);
                assert_eq!(counts, if is_exact { (1, 0) } else { (0, 1) });
                assert_eq!(saved.largest_change > 900_000, !is_exact);
                assert_eq!(saved.has_verdict(), is_exact);
            }
            // Like the clocks of the host, which would be 5 ms wrong.
            if rate != 1.0 {
                let mut saved = SavedClocks::default();
                saved
                    .saved(&first, after(Duration::ZERO), after(2 * half))
                    .unwrap();
                let second = later(&first, PASSED.mul_f64(rate), PASSED.mul_f64(rate));
                let result = saved.saved(&second, after(PASSED), after(PASSED + 2 * half));
                result.unwrap_err();
            }
        }
    }
}

/// A save after a restore always has something to be compared with.
#[test]
fn lost_clocks_of_a_restore_are_found() {
    let lost = |first, first_skipped, unknown| {
        let mut saved = SavedClocks::default();
        (saved.compared, saved.skipped) = (10, 1);
        (saved.first, saved.first_skipped, saved.unknown) = (first, first_skipped, unknown);
        catch_unwind(|| saved.check(3)).is_err()
    };
    assert!(!lost(3, 0, 1));
    assert!(!lost(2, 1, 1));
    assert!(lost(4, 0, 1));
    assert!(lost(3, 1, 1));
    assert!(lost(3, 0, 2));
}

#[test]
fn a_guest_survives_random_operations() {
    let seed = seed();
    for xapic in [false, true] {
        perform_randomly(xapic, 40, Duration::MAX, seed);
    }
}

#[test]
fn linux_goes_on_after_each_move() {
    let seed = seed();
    for parameters in LINUX {
        repeat_with_linux(Step::Move, parameters, 10, seed);
    }
}

/// Runs both at the same time.
fn in_both_modes<T: Copy + Send>(modes: [T; 2], test: impl Fn(T) + Sync) {
    thread::scope(|scope| {
        for mode in modes {
            let test = &test;
            scope.spawn(move || test(mode));
        }
    });
}

fn moves() -> u64 {
    setting("TIVISOR_STRESS_MOVES", 1000)
}

#[test]
#[ignore = "takes minutes"]
fn nothing_is_lost_long() {
    let seed = seed();
    in_both_modes([false, true], |xapic| {
        repeat(Step::Nothing, xapic, moves(), seed);
        repeat(Step::Pause, xapic, moves(), seed);
        repeat(Step::Move, xapic, moves(), seed);
    });
}

#[test]
#[ignore = "takes minutes"]
fn a_guest_survives_random_operations_long() {
    let seed = seed();
    let limit = Duration::from_secs(setting("TIVISOR_STRESS_SECONDS", 120));
    in_both_modes([false, true], |xapic| {
        perform_randomly(xapic, u64::MAX, limit, seed);
    });
}

#[test]
#[ignore = "takes minutes"]
fn linux_goes_on_after_each_move_long() {
    let seed = seed();
    in_both_modes(LINUX, |parameters| {
        for step in [Step::Nothing, Step::Pause, Step::Move] {
            repeat_with_linux(step, parameters, moves(), seed);
        }
    });
}
