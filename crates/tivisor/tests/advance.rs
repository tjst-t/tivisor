//! A machine that continues with the real time after a restore (S-T3, D-7).
//!
//! `clock.rs` has the tests of the clocks and the timers. Here, the saved time is changed, so that
//! the save seems to be older than it is.

use std::fs::File;
use std::panic;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tivisor::bus::{ConfigChange, Device};
use tivisor::clock::{ClockError, ClockState, GuestTime, TscFrequency};
use tivisor::control::Event;
use tivisor::host::Host;
use tivisor::linux::Kernel;
use tivisor::machine::{
    BootSource, Config, End, Machine, MachineError, MachineHandle, OperationError, SavedVm, VmState,
};
use tivisor::restore::{PreparedVm, RestoreConfig, Restored, VmNotRestored};
use tivisor::save::SaveFiles;
use tivisor::saved::SavedState;
use tivisor::topology::Topology;
use tivisor::vm::RamAllocation;
use tivisor::vmgenid::OnRestore;

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/busy_linux.rs"]
mod busy_linux;
#[path = "common/linux_events.rs"]
mod linux_events;
#[path = "common/measure.rs"]
mod measure;
#[path = "common/remote.rs"]
mod remote;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/time_reader.rs"]
mod time_reader;
#[path = "common/wait.rs"]
mod wait;
use busy_linux::{Files, assert_no_problems, text, wait_for_all_cpus};
use remote::{Output, TIMEOUT};
use time_reader::{Step, Times, sort_steps};

const RAM: u64 = 32 << 20;
const LINUX_RAM: u64 = 256 << 20;
const HOUR: Duration = Duration::from_secs(3600);
/// The longest time that a guest can miss without an exception.
const LIMIT: Duration = match GuestTime::REAL {
    GuestTime::Real { max } => max,
    GuestTime::Saved => panic!("not the real time"),
};
/// Longer than any test.
const ANY: GuestTime = GuestTime::Real { max: Duration::MAX };

// Sends something to the serial port, forever.
machine_code!(
    runs,
    "1: mov edx, 0x3f8",
    "mov al, 0x2e",
    "out dx, al",
    "mov ecx, 1000",
    "2: pause",
    "dec ecx",
    "jnz 2b",
    "jmp 1b",
);

fn host() -> Host {
    Host::open().expect("these tests need a host that passes `tivisor check`")
}

fn small_config(vcpus: u32, output: &Output) -> Config {
    let boot = BootSource::Kernel(Kernel::new(boot::bzimage(runs())));
    let mut config = Config::new(Topology::one_package(vcpus), RAM, boot, Duration::ZERO);
    config.serial = Box::new(output.clone());
    config
}

#[track_caller]
fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < TIMEOUT, "waited too long: {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

fn len(output: &Output) -> usize {
    output.0.lock().unwrap().len()
}

struct Running {
    handle: MachineHandle,
    events: Receiver<Event>,
    thread: JoinHandle<Result<End, MachineError>>,
}

impl Running {
    /// `create` gets a configuration that sends the events.
    fn new(
        mut config: Config,
        create: impl FnOnce(Config) -> Result<Machine, MachineError>,
    ) -> Result<Self, MachineError> {
        let (sender, events) = channel();
        config.on_event = Box::new(move |_, event| {
            // The others depend on the host.
            if matches!(
                event,
                Event::Restored(_) | Event::RealTimeWentBack { .. } | Event::Failed { .. }
            ) {
                let _ = sender.send(event);
            }
        });
        let mut machine = create(config)?;
        Ok(Self {
            handle: machine.handle(),
            events,
            thread: thread::spawn(move || machine.run()),
        })
    }

    fn restore(
        config: Config,
        state: SavedState,
        ram: &File,
        waits: bool,
        time: GuestTime,
    ) -> Result<Self, MachineError> {
        Self::new(config, |config| {
            let saved = SavedVm {
                state,
                ram,
                generation_id: OnRestore::Keep,
                waits,
                time,
            };
            Machine::restore(host(), config, saved, &|| false)
        })
    }

    fn wait_until_prepared(&self) {
        wait_until("the preparation", || {
            self.handle.state() == VmState::Prepared
        });
    }

    fn save(&self, files: &Files) -> SavedState {
        let to = SaveFiles {
            state: &files.state,
            ram: &files.ram,
        };
        self.handle.save(&to, TIMEOUT, &|| false).unwrap();
        SavedState::read_from_file(&files.state).unwrap()
    }

    /// What the restore tells, and by how much the clock of the host is behind.
    fn restored(&self) -> (Restored, Option<Duration>) {
        let next = || self.events.recv_timeout(TIMEOUT).unwrap();
        // It can come before or after the other one.
        let mut behind = None;
        loop {
            match next() {
                Event::RealTimeWentBack { by } => {
                    assert_eq!(behind.replace(by), None);
                }
                Event::Restored(restored) => {
                    let others: Vec<_> = self.events.try_iter().collect();
                    for event in others {
                        let Event::RealTimeWentBack { by } = event else {
                            panic!("{event:?}");
                        };
                        assert_eq!(behind.replace(by), None);
                    }
                    return (*restored, behind);
                }
                event => panic!("{event:?}"),
            }
        }
    }

    fn end(self) {
        self.handle.end();
        assert_eq!(wait::join(self.thread, TIMEOUT).unwrap(), End::Requested);
        assert_eq!(self.events.try_iter().collect::<Vec<_>>(), []);
    }
}

fn save_small(vcpus: u32, files: &Files) -> SavedState {
    let output = Output::default();
    let config = small_config(vcpus, &output);
    let running = Running::new(config, |config| Machine::new(host(), config)).unwrap();
    wait_until("the guest runs", || len(&output) >= 100);
    let state = running.save(files);
    running.end();
    state
}

/// The time of the host since 1970.
fn now() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap()
}

/// How far the clock of the host is ahead of the one that nobody sets. NTP corrects the speed of
/// both, so only a step changes this.
fn real_time_offset() -> Duration {
    let read = || {
        let before = Instant::now();
        let real = now();
        (before.elapsed(), real - before.duration_since(origin()))
    };
    // An interruption of the reading would look like a step.
    (0..20).map(|_| read()).min().unwrap().1
}

/// Any time before the first use.
fn origin() -> Instant {
    static ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);
    *ORIGIN
}

/// Runs a test that needs a steady clock. If someone has set the clock of the host in the
/// meantime, a failure means nothing.
fn unless_the_clock_steps(test: fn()) {
    const STEP: Duration = Duration::from_micros(20);
    origin();
    for _ in 0..3 {
        let before = real_time_offset();
        let Err(failure) = panic::catch_unwind(test) else {
            return;
        };
        let step = real_time_offset().abs_diff(before);
        if step < STEP {
            panic::resume_unwind(failure);
        }
        println!("the clock of the host has changed by {step:?}");
    }
    panic!("the clock of the host changes all the time");
}

fn save_was_at(state: &mut SavedState, time: Duration) {
    state.contents.clocks.real_time = time.as_nanos() as u64;
}

/// As if the guest had been stopped since this long.
fn stopped_for(state: &SavedState, time: Duration) -> SavedState {
    let mut state = state.clone();
    save_was_at(&mut state, now() - time);
    state
}

fn saved_at(state: &SavedState) -> Duration {
    Duration::from_nanos(state.contents.clocks.real_time)
}

/// The usual restore does not depend on the clocks of the hosts. The other one counts everything
/// until the VM continues, also the time in which it waits.
#[test]
fn a_guest_continues_with_the_time_of_the_save_or_with_the_real_time() {
    unless_the_clock_steps(|| {
        let files = Files::in_memory();
        let saved = save_small(2, &files);
        for (time, waits, stopped) in [
            (GuestTime::default(), false, HOUR * 24 * 365),
            (GuestTime::default(), true, HOUR),
            (GuestTime::REAL, false, Duration::ZERO),
            (GuestTime::REAL, true, LIMIT / 2),
            (ANY, true, HOUR * 24 * 30),
        ] {
            let state = stopped_for(&saved, stopped);
            let since = saved_at(&state);
            let output = Output::default();
            let config = small_config(2, &output);
            let running = Running::restore(config, state, &files.ram, waits, time).unwrap();
            let mut earliest = Duration::ZERO;
            if waits {
                running.wait_until_prepared();
                thread::sleep(Duration::from_millis(300));
                earliest = now() - since;
                assert!(earliest >= stopped + Duration::from_millis(300));
                running.handle.resume(TIMEOUT).unwrap();
            }
            let (restored, behind) = running.restored();
            let latest = now() - since;
            println!("{time:?}, {stopped:?}: {:?}", restored.advanced);
            assert_eq!(behind, None);
            if time == GuestTime::Saved {
                assert_eq!(restored.advanced, Duration::ZERO);
                assert_eq!(restored.advance_delay, Duration::ZERO);
            } else {
                assert!(restored.advance_delay > Duration::ZERO);
                let range = earliest.max(stopped)..=latest;
                assert!(range.contains(&restored.advanced), "{restored:?} {range:?}");
            }
            wait_until("the guest runs", || len(&output) >= 100);
            running.end();
        }
    });
}

/// How far kvmclock has moved, and how much time has passed on the clocks of the hosts.
fn moved(saved: &ClockState, now: &ClockState) -> [Duration; 2] {
    let kvmclock = now.kvmclock - saved.kvmclock;
    [kvmclock, now.real_time - saved.real_time].map(Duration::from_nanos)
}

/// The guest is behind the real time by as long as it takes to set the clocks after the time was
/// read. The restore tells how long that was.
#[test]
fn the_clocks_of_the_guest_follow_the_real_time() {
    unless_the_clock_steps(|| {
        /// Usually much less than a millisecond, but the host can interrupt the restore.
        const LONG: Duration = Duration::from_millis(10);
        let files = Files::in_memory();
        // With many vCPUs, it takes about as long as that, so this only finds a mistake that costs much.
        for (vcpus, long) in [(1, LONG), (4, LONG), (255, 100 * LONG)] {
            let saved = save_small(vcpus, &files);
            let was_quick = |_| how_far_clocks_are_behind(&saved, &files) < long;
            assert!((0..20).any(was_quick), "{vcpus} vCPUs: always slow");
        }
    });
}

/// Checks the clocks after a restore, and returns [`Restored::advance_delay`].
fn how_far_clocks_are_behind(saved: &SavedState, files: &Files) -> Duration {
    let state = stopped_for(saved, LIMIT);
    let config = RestoreConfig {
        variables: None,
        ram: &files.ram,
        ram_allocation: RamAllocation::OnDemand,
        max_ram: RAM,
        generation_id: OnRestore::Keep,
        time: ANY,
        serial: Box::new(std::io::sink()),
        add_devices: &mut |_, _, _| Ok(()),
    };
    let vm = PreparedVm::new(&host(), state.clone(), config, &|| false).unwrap();
    let start = Instant::now();
    let vm = vm.commit().unwrap();
    let contents = vm.contents().unwrap();
    let longest = start.elapsed();
    let delay = vm.restored().advance_delay;
    let [guest, real] = moved(&state.contents.clocks, &contents.clocks);
    let behind = real.saturating_sub(guest);
    println!(
        "{} vCPUs: {behind:?} behind, {:?}, delay {delay:?}",
        contents.vcpus.len(),
        guest.saturating_sub(real)
    );
    // NTP can correct the clock of the host while this runs, by up to 500 ppm. The restore reads the
    // clocks with an error of up to 10 us too.
    let errors = state.contents.clocks.error + contents.clocks.error;
    let tolerance = longest / 1000 + Duration::from_micros(10) + Duration::from_nanos(errors);
    assert!(guest <= real + tolerance, "{guest:?} {real:?}");
    assert!(behind <= delay + tolerance, "{behind:?}, delay {delay:?}");
    assert!(delay <= longest);
    assert!(guest >= LIMIT);
    delay
}

/// The clock of this host is wrong, or the one of the host that saved the VM was.
#[test]
fn a_real_time_before_the_save_is_a_warning() {
    unless_the_clock_steps(|| {
        let files = Files::in_memory();
        let mut state = save_small(1, &files);
        let start = now();
        save_was_at(&mut state, start + HOUR * 5);
        for time in [GuestTime::REAL, GuestTime::Saved] {
            let output = Output::default();
            let config = small_config(1, &output);
            let running = Running::restore(config, state.clone(), &files.ram, false, time).unwrap();
            wait_until("the guest runs", || len(&output) >= 100);
            let (restored, behind) = running.restored();
            assert_eq!(restored.advanced, Duration::ZERO);
            if time == GuestTime::Saved {
                assert_eq!(behind, None);
            } else {
                let behind = behind.expect("a warning");
                let least = HOUR * 5 - (now() - start);
                assert!((least..=HOUR * 5).contains(&behind), "{behind:?}");
            }
            running.end();
        }
    });
}

fn assert_too_long(error: &MachineError, max: Duration, longest: Duration) {
    let MachineError::NotRestored(VmNotRestored::Clocks(ClockError::TooLong {
        passed,
        stopped,
        max: limit,
    })) = error
    else {
        panic!("{error}");
    };
    assert_eq!(*limit, max);
    // It can be too long because of the few moments before the save.
    let missed = *passed + *stopped;
    assert!(missed > max && *passed <= longest, "{passed:?} {stopped:?}");
}

#[test]
fn a_guest_does_not_miss_more_time_than_allowed() {
    unless_the_clock_steps(|| {
        let files = Files::in_memory();
        let saved = save_small(1, &files);
        let output = Output::default();
        let state = stopped_for(&saved, LIMIT + Duration::from_millis(1));
        let since = saved_at(&state);
        let restore = |time| {
            let config = small_config(1, &output);
            Running::restore(config, state.clone(), &files.ram, true, time)
        };
        // There is not even a VM that waits.
        let error = restore(GuestTime::REAL).err().expect("too late");
        assert_too_long(&error, LIMIT, now() - since);
        // Someone allows it.
        let running = restore(GuestTime::Real { max: LIMIT * 2 }).unwrap();
        running.wait_until_prepared();
        running.handle.resume(TIMEOUT).unwrap();
        assert!(running.restored().0.advanced > LIMIT);
        running.end();
    });
}

/// Linux has the same problem whether it has missed the time before or after the save. A stop that
/// was long already is no reason to refuse the time of the save, because it is not possible to undo
/// it.
#[test]
fn the_stop_before_the_save_counts_for_the_limit() {
    unless_the_clock_steps(|| {
        /// More than the restore needs until it decides, unless the host is very busy.
        const SPARE: Duration = Duration::from_secs(100);
        const MOMENT: Duration = Duration::from_millis(1);
        let files = Files::in_memory();
        let saved = save_small(1, &files);
        let restore = |stopped: Duration, passed, time| {
            let mut state = stopped_for(&saved, passed);
            state.contents.clocks.stopped = stopped.as_nanos() as u64;
            let output = Output::default();
            let config = small_config(1, &output);
            Running::restore(config, state, &files.ram, false, time)
        };
        for (stopped, passed) in [
            (LIMIT / 2, LIMIT / 2 + MOMENT),
            (LIMIT, MOMENT),
            (LIMIT * 100, Duration::ZERO),
        ] {
            let error = restore(stopped, passed, GuestTime::REAL).err().unwrap();
            let MachineError::NotRestored(VmNotRestored::Clocks(ClockError::TooLong {
                passed: told_passed,
                stopped: told_stopped,
                max,
            })) = error
            else {
                panic!("{error}");
            };
            assert_eq!((told_stopped, max), (stopped, LIMIT));
            assert!(told_passed >= passed, "{told_passed:?} {passed:?}");
        }
        for (stopped, passed, time) in [
            (LIMIT / 2, LIMIT / 2 - SPARE, GuestTime::REAL),
            (LIMIT - SPARE, Duration::ZERO, GuestTime::REAL),
            (LIMIT * 100, LIMIT, GuestTime::Saved),
            (LIMIT, LIMIT, ANY),
        ] {
            let running = restore(stopped, passed, time).unwrap();
            assert_eq!(running.restored().0.stopped, stopped);
            running.end();
        }
    });
}

/// The time was not over when the VM was prepared. Nothing of the saved data has been used, so
/// another restore can follow.
#[test]
fn the_time_can_run_out_while_a_vm_waits() {
    unless_the_clock_steps(|| {
        let files = Files::in_memory();
        let saved = save_small(1, &files);
        let since = saved_at(&saved);
        let output = Output::default();
        let restore = |time| {
            let config = small_config(1, &output);
            Running::restore(config, saved.clone(), &files.ram, true, time)
        };
        // A busy host can need any time for the preparation.
        let mut left = Duration::from_secs(1);
        let (running, max) = loop {
            let max = now() - since + left;
            match restore(GuestTime::Real { max }) {
                Ok(running) => break (running, max),
                Err(e) => assert_too_long(&e, max, now() - since),
            }
            left *= 2;
            assert!(left < TIMEOUT);
        };
        running.wait_until_prepared();
        wait_until("the end of the time", || now() - since > max);
        let result = running.handle.resume(TIMEOUT);
        assert_eq!(result, Err(OperationError::Ended));
        let error = wait::join(running.thread, TIMEOUT).unwrap_err();
        assert_too_long(&error, max, now() - since);
        assert!(!running.handle.has_started());
        assert_eq!(running.events.try_iter().collect::<Vec<_>>(), []);
        assert_eq!(len(&output), 0);

        let running = restore(ANY).unwrap();
        running.wait_until_prepared();
        running.handle.resume(TIMEOUT).unwrap();
        wait_until("the guest runs", || len(&output) >= 100);
        running.restored();
        running.end();
    });
}

/// Turns off the reports about RCU Tasks, and nothing else.
///
/// They count the time that the guest has missed (S-T3): if Linux is waiting for something when it
/// is saved, as it often does just after its start, it has then waited for all of it. The notice of
/// the pause (S-T4) does not prevent that. Linux only tells it and goes on. The checks for a CPU or
/// a process that hangs stay on, and must not find anything.
const RCU_TASKS: &str = "rcupdate.rcu_task_stall_timeout=0 rcupdate.rcu_task_stall_info=0";

fn set_command_line(config: &mut Config) {
    let BootSource::Kernel(kernel) = &mut config.boot else {
        panic!("another way to boot");
    };
    kernel.command_line = format!("console=ttyS0 panic=-1 {RCU_TASKS}").into_bytes();
}

/// The kernel repeats its parameters, whose names look like a problem.
fn assert_no_problems_but_parameters(text: &str) {
    let lines = text
        .split_inclusive('\n')
        .filter(|line| !line.contains("rcu_task_stall_"));
    assert_no_problems(&lines.collect::<String>());
}

// Prints the values of the parameters in [`RCU_TASKS`].
machine_code!(
    parameters_init,
    "sub rsp, 4096",
    "mov eax, 83", // mkdir
    "lea rdi, [rip + 20f]",
    "mov esi, 0x1ed",
    "syscall",      // may exist
    "mov eax, 165", // mount
    "lea rdi, [rip + 21f]",
    "lea rsi, [rip + 20f]",
    "lea rdx, [rip + 21f]",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "syscall",
    "lea rdi, [rip + 22f]",
    "call 1f",
    "lea rdi, [rip + 23f]",
    "call 1f",
    "2: mov eax, 34", // pause
    "syscall",
    "jmp 2b",
    // Prints a `=` and the file.
    "1: mov byte ptr [rsp + 64], 0x3d",
    "mov eax, 2", // open
    "xor esi, esi",
    "syscall",
    "mov edi, eax",
    "xor eax, eax", // read
    "lea rsi, [rsp + 65]",
    "mov edx, 64",
    "syscall",
    "test rax, rax",
    "js 3f",
    "lea rdx, [rax + 1]",
    "mov eax, 1", // write
    "mov edi, 1",
    "lea rsi, [rsp + 64]",
    "syscall",
    "3: ret",
    "20: .asciz \"/sys\"",
    "21: .asciz \"sysfs\"",
    "22: .asciz \"/sys/module/rcupdate/parameters/rcu_task_stall_timeout\"",
    "23: .asciz \"/sys/module/rcupdate/parameters/rcu_task_stall_info\"",
);

/// Linux ignores a parameter that it does not know, and then the tests below would fail sometimes.
#[test]
fn linux_accepts_the_parameters() {
    let output = Output::default();
    let mut config = busy_linux::config(LINUX_RAM, &output);
    config.boot = BootSource::Kernel(Kernel {
        image: boot::kernel(),
        initramfs: boot::cpio("init", &boot::elf(parameters_init())),
        command_line: Vec::new(),
    });
    set_command_line(&mut config);
    let running = Running::new(config, |config| Machine::new(host(), config)).unwrap();
    let values = || {
        let text = boot::program_output(&text(&output, 0));
        let lines = text
            .lines()
            .filter_map(|line| line.trim().strip_prefix('='));
        lines.map(str::to_owned).collect::<Vec<_>>()
    };
    wait_until("both values", || values().len() == 2);
    assert_eq!(values(), ["0", "0"]);
    running.end();
}

/// Each process has slept or used the clock when 10 minutes pass at once. Nothing of Linux may take
/// that for a CPU that hangs.
#[test]
fn linux_does_not_complain_about_the_longest_usual_advance() {
    unless_the_clock_steps(|| {
        let files = Files::on_disk();
        let output = Output::default();
        let mut config = busy_linux::config(LINUX_RAM, &output);
        set_command_line(&mut config);
        let running = Running::new(config, |config| Machine::new(host(), config)).unwrap();
        wait_for_all_cpus(&output, 0, || format!("{:?}", running.handle.result()));
        let saved = running.save(&files);
        running.end();

        let output = Output::default();
        let config = busy_linux::config(LINUX_RAM, &output);
        let state = stopped_for(&saved, LIMIT);
        let running = Running::restore(config, state, &files.ram, false, ANY).unwrap();
        // Longer than a CPU may hang before Linux complains.
        let start = Instant::now();
        let mut from = 0;
        while start.elapsed() < Duration::from_secs(25) {
            wait_for_all_cpus(&output, from, || format!("{:?}", running.handle.result()));
            from = len(&output);
        }
        assert!(running.restored().0.advanced >= LIMIT);
        running.end();
        assert_no_problems_but_parameters(&text(&output, 0));
    });
}

/// A process that sleeps for so many seconds, and one for more.
const SLEEPS: [Duration; 2] = [Duration::from_secs(300), Duration::from_secs(620)];
const REPORTS: u16 = 0x5e0;

// One process sleeps for 300 s, and another one for 620 s. Each tells when it begins, and then for
// how many nanoseconds it has slept. The first process writes to another port every 10 ms.
machine_code!(
    sleeping_init,
    "sub rsp, 4096",
    "mov eax, 172", // iopl, also for the children
    "mov edi, 3",
    "syscall",
    "mov r14d, 0x5e0",
    "mov r15d, 300",
    "mov eax, 57", // fork
    "syscall",
    "test eax, eax",
    "jz 2f",
    "mov r14d, 0x5e8",
    "mov r15d, 620",
    "mov eax, 57",
    "syscall",
    "test eax, eax",
    "jz 2f",
    "1: mov qword ptr [rsp], 0",
    "mov qword ptr [rsp + 8], 10000000",
    "mov eax, 35", // nanosleep
    "mov rdi, rsp",
    "xor esi, esi",
    "syscall",
    "mov edx, 0x5f0",
    "out dx, eax",
    "jmp 1b",
    // The time is absolute, so it does not matter whether the process sleeps already.
    "2: mov eax, 228", // clock_gettime
    "mov edi, 1",      // CLOCK_MONOTONIC
    "mov rsi, rsp",
    "syscall",
    "mov r12, [rsp]",
    "mov r13, [rsp + 8]",
    "add [rsp], r15",
    "mov edx, r14d",
    "xor eax, eax",
    "out dx, eax",
    "mov eax, 230", // clock_nanosleep
    "mov edi, 1",
    "mov esi, 1", // TIMER_ABSTIME
    "mov rdx, rsp",
    "xor r10d, r10d",
    "syscall",
    "test eax, eax",
    "jnz 3f",
    "mov eax, 228",
    "mov edi, 1",
    "mov rsi, rsp",
    "syscall",
    "mov rax, [rsp]",
    "sub rax, r12",
    "imul rax, rax, 1000000000",
    "add rax, [rsp + 8]",
    "sub rax, r13",
    "mov edx, r14d",
    "out dx, eax",
    "shr rax, 32",
    "add edx, 4",
    "out dx, eax",
    "3: mov eax, 34", // pause
    "syscall",
    "jmp 3b",
);

/// What the guest has written.
#[derive(Default)]
struct Reports(Mutex<Seen>);

#[derive(Default, Clone)]
struct Seen {
    /// Of each process that sleeps.
    values: [Vec<u32>; 2],
    beats: usize,
}

impl Reports {
    fn seen(&self) -> Seen {
        self.0.lock().unwrap().clone()
    }

    fn add_to(self: &Arc<Self>, config: &mut Config) {
        let this = Arc::clone(self);
        config.add_devices = Box::new(move |_, _, editor| {
            editor.add_ports(REPORTS, 0x14, Arc::clone(&this) as _)?;
            Ok(())
        });
    }
}

impl Device for Reports {
    fn read(&self, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
        data.fill(0xff);
        None
    }
    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        let mut seen = self.0.lock().unwrap();
        match (offset, data.try_into().map(u32::from_le_bytes)) {
            (0 | 4, Ok(value)) => seen.values[0].push(value),
            (8 | 12, Ok(value)) => seen.values[1].push(value),
            (16, Ok(0)) => seen.beats += 1,
            // The guest fails the test like this, because it never continues.
            _ => {}
        }
        None
    }
}

/// One process should have woken up while the guest was stopped, and the other one only a little
/// later.
#[test]
fn processes_wake_up_in_time_after_the_longest_usual_advance() {
    unless_the_clock_steps(|| {
        // Much less than an error of the whole time, but more than a busy host needs.
        const LATE: Duration = Duration::from_secs(100);
        let config = |output: &Output, reports: &Arc<Reports>| {
            let mut config = busy_linux::config(LINUX_RAM, output);
            config.boot = BootSource::Kernel(Kernel {
                image: boot::kernel(),
                initramfs: boot::cpio("init", &boot::elf(sleeping_init())),
                command_line: Vec::new(),
            });
            set_command_line(&mut config);
            reports.add_to(&mut config);
            config
        };
        let (output, reports) = (Output::default(), Arc::<Reports>::default());
        let running = Running::new(config(&output, &reports), |c| Machine::new(host(), c)).unwrap();
        let begun = || reports.seen().values.map(|v| v.len()) == [1, 1];
        wait_until("both processes begin", begun);
        // Now both sleep.
        let beats = reports.seen().beats;
        wait_until("the guest runs", || reports.seen().beats > beats + 20);
        let files = Files::on_disk();
        let saved = running.save(&files);
        running.end();
        assert_no_problems_but_parameters(&text(&output, 0));

        let (output, reports) = (Output::default(), Arc::<Reports>::default());
        let state = stopped_for(&saved, LIMIT);
        let config = config(&output, &reports);
        let running = Running::restore(config, state, &files.ram, false, ANY).unwrap();
        let advanced = running.restored().0.advanced;
        assert!(advanced >= LIMIT);
        for (i, length) in SLEEPS.into_iter().enumerate() {
            wait_until("a process wakes up", || reports.seen().values[i].len() == 2);
            let values = &reports.seen().values[i];
            let slept = u64::from(values[1]) << 32 | u64::from(values[0]);
            let slept = Duration::from_nanos(slept);
            println!("{length:?}: slept for {slept:?}, advanced by {advanced:?}");
            // Nobody can wake up while the guest is stopped.
            let due = length.max(advanced);
            assert!(slept >= due, "{slept:?} {due:?}");
            assert!(slept < due + LATE, "{slept:?} {due:?}");
        }
        let beats = reports.seen().beats;
        wait_until("the guest runs", || reports.seen().beats > beats + 100);
        running.end();
        assert_no_problems_but_parameters(&text(&output, 0));
    });
}

/// What the processes have seen after a restore.
struct AfterRestore {
    /// The steps over the time that the guest has missed.
    over_all: Vec<Step>,
    /// The steps that no working clock makes.
    wrong: Vec<Step>,
    tsc: TscFrequency,
    /// By Linux.
    printed: String,
}

/// Saves a guest that reads its clock all the time, and restores it when it has missed so much time.
/// Each save is restored once.
fn steps_after_restores(clocksource: &str, missed: Duration, times: usize) -> Vec<AfterRestore> {
    let config = |output: &Output, seen: &Arc<Times>| {
        let parameters = format!("{RCU_TASKS} clocksource={clocksource}");
        time_reader::config(LINUX_RAM, &parameters, output, seen)
    };
    let (output, seen) = (Output::default(), Arc::<Times>::default());
    let running = Running::new(config(&output, &seen), |c| Machine::new(host(), c)).unwrap();
    wait_until("the clock source", || {
        // Another one can come first. This is also the beginning of the name of another one.
        let line = format!("Switched to clocksource {clocksource}\r\n");
        text(&output, 0).contains(&line) && seen.have_gone_on(1)
    });
    let mut all = Vec::new();
    for _ in 0..times {
        let files = Files::in_memory();
        let state = stopped_for(&running.save(&files), missed);
        running.handle.resume(TIMEOUT).unwrap();

        let (output, seen) = (Output::default(), Arc::<Times>::default());
        let config = config(&output, &seen);
        let restored = Running::restore(config, state, &files.ram, false, ANY).unwrap();
        let told = restored.restored().0;
        let advanced = told.advanced;
        assert!(advanced >= missed);
        wait_until("all processes read the clock", || seen.have_gone_on(6));
        restored.end();
        let (over_all, wrong) = sort_steps(&seen.seen().steps, advanced);
        all.push(AfterRestore {
            over_all,
            wrong,
            tsc: told.tsc_frequency,
            printed: text(&output, 0),
        });
    }
    running.end();
    let switches = text(&output, 0).matches("Switched to clocksource").count();
    println!("{clocksource}: {switches} switches of the clock source");
    all
}

fn check_steps(missed: Duration, times: usize) {
    for clocksource in ["tsc", "kvm-clock"] {
        for after in steps_after_restores(clocksource, missed, times) {
            assert_no_problems_but_parameters(&after.printed);
            let AfterRestore {
                over_all,
                wrong,
                tsc,
                ..
            } = after;
            assert!(wrong.is_empty(), "{clocksource}, {tsc:?}: {wrong:?}");
            let mut cpus: Vec<_> = over_all.iter().map(|step| step.cpu).collect();
            cpus.sort_unstable();
            assert_eq!(cpus, [0, 1, 2, 3], "{clocksource}: {over_all:?}");
        }
    }
}

/// A few restores find an error of Linux only if it comes often. The long test finds more, and
/// `clock/tests.rs` checks the limit itself.
#[test]
fn the_clock_of_linux_never_goes_back_after_the_longest_usual_advance() {
    unless_the_clock_steps(|| check_steps(LIMIT, 3));
}

/// An error that depends on the moment of the save is rare.
#[test]
#[ignore = "takes minutes"]
fn the_clock_of_linux_never_goes_back_after_the_longest_usual_advance_long() {
    unless_the_clock_steps(|| check_steps(LIMIT, 250));
}

/// Lets Linux run as on a host with another TSC frequency, and restores it from many saves. The time on
/// its kvmclock page is then ahead of the kvmclock of KVM, more the longer it has run (S-T3). A test
/// that does not see it can have been lucky: with the kvmclock of KVM, a few of the restores went back.
#[test]
#[ignore = "takes minutes"]
fn the_clock_of_linux_never_goes_back_with_another_tsc_frequency_long() {
    const KHZ: u32 = 2_900_000;
    const RUNS: Duration = Duration::from_secs(120);
    let config = |output: &Output, seen: &Arc<Times>| {
        let parameters = format!("{RCU_TASKS} clocksource=kvm-clock");
        time_reader::config(LINUX_RAM, &parameters, output, seen)
    };
    let (output, seen) = (Output::default(), Arc::<Times>::default());
    let first = Running::new(config(&output, &seen), |c| Machine::new(host(), c)).unwrap();
    wait_until("the clock source", || {
        text(&output, 0).contains("Switched to clocksource kvm-clock\r\n") && seen.have_gone_on(1)
    });
    let files = Files::in_memory();
    let mut state = first.save(&files);
    first.end();
    let clocks = &mut state.contents.clocks;
    if clocks.host_khz.abs_diff(KHZ) < clocks.host_khz / 1000 || !clocks.was_common {
        println!("NOT TESTED, this host has nearly {KHZ} kHz or no common clock");
        return;
    }
    // KVM writes the page for this frequency from now on. Linux only reads the page.
    (clocks.tsc_khz, clocks.tsc_was_scaled) = (KHZ, true);

    let (output, seen) = (Output::default(), Arc::<Times>::default());
    let config_of_one = config(&output, &seen);
    let running = Running::restore(config_of_one, state, &files.ram, false, GuestTime::Saved);
    let running = match running {
        Err(MachineError::NotRestored(VmNotRestored::Clocks(ClockError::NoScaling { .. }))) => {
            println!("NOT TESTED, this host cannot scale the TSC");
            return;
        }
        running => running.unwrap(),
    };
    running.restored();
    // No real restore changes the frequency of a guest, so this one is no part of the test: until vCPU 0
    // runs, the page that the vDSO reads is still for the old one. After this, all processes have
    // started another round since then.
    wait_until("the page of each vCPU", || seen.have_gone_on(1));
    let rounds = seen.seen().beats.into_iter().max().unwrap() + 2;
    wait_until("the processes go on", || seen.have_gone_on(rounds));
    let from_change = seen.seen().steps.len();
    thread::sleep(RUNS);
    let goes_back = |seen: &Times| {
        let steps = seen.seen().steps;
        steps
            .into_iter()
            .filter(|s| s.length() < 0)
            .collect::<Vec<_>>()
    };
    for (n, time) in [GuestTime::Saved, ANY]
        .into_iter()
        .cycle()
        .take(40)
        .enumerate()
    {
        let files = Files::in_memory();
        let state = running.save(&files);
        running.handle.resume(TIMEOUT).unwrap();
        let (output, seen) = (Output::default(), Arc::<Times>::default());
        let config = config(&output, &seen);
        let restored = Running::restore(config, state, &files.ram, false, time).unwrap();
        restored.restored();
        wait_until("all processes read the clock", || seen.have_gone_on(6));
        restored.end();
        assert_eq!(
            goes_back(&seen).len(),
            0,
            "{n}, {time:?}: {:?}",
            goes_back(&seen)
        );
        assert_no_problems_but_parameters(&text(&output, 0));
    }
    let steps = seen.seen().steps.split_off(from_change);
    let back: Vec<_> = steps.iter().filter(|s| s.length() < 0).collect();
    assert!(back.is_empty(), "the VM that was saved: {back:?}");
    running.end();
}

/// Shows why the usual limit is so short, and that the tests above can find such an error. It is not
/// sure how often it comes. Settings: `TIVISOR_MISSED` has the seconds, separated by commas, and
/// `TIVISOR_TIMES` the number of restores. It comes more often if the vCPUs share fewer CPUs of the
/// host, for example with `taskset -c 0-1`.
#[test]
#[ignore = "measures only"]
fn measure_wrong_times_after_long_advances() {
    if !measure::wanted() {
        return;
    }
    let setting = |name, default: &str| std::env::var(name).unwrap_or(default.to_owned());
    let times = setting("TIVISOR_TIMES", "50").parse().unwrap();
    for missed in setting("TIVISOR_MISSED", "600,1200,3600,86400").split(',') {
        let missed = Duration::from_secs(missed.parse().unwrap());
        for clocksource in ["tsc", "kvm-clock"] {
            let all = steps_after_restores(clocksource, missed, times);
            let messages = all.iter().filter(|after| !after.printed.is_empty());
            for after in messages.clone() {
                println!("  Linux: {}", after.printed.lines().next().unwrap());
            }
            let wrong = all.iter().map(|after| &after.wrong);
            let wrong: Vec<_> = wrong.filter(|steps| !steps.is_empty()).collect();
            for steps in &wrong {
                for step in steps.iter().take(8) {
                    println!("  {step:?}: {} s", step.length() as f64 / 1e9);
                }
                println!("  --");
            }
            let steps = || wrong.iter().copied().flatten();
            let back = steps().filter(|step| step.length() < 0).count();
            let from_kernel = steps().filter(|step| step.is_from_kernel).count();
            println!(
                "{missed:?}, {clocksource}: wrong in {} of {times} restores, messages in {}; {} \
                 steps, {back} go back, {from_kernel} from a system call; load average {}",
                wrong.len(),
                messages.count(),
                steps().count(),
                std::fs::read_to_string("/proc/loadavg").unwrap().trim(),
            );
        }
    }
}
