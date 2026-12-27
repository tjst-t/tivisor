//! How long a guest has been stopped, over several pauses, saves and restores (S-T3).

use std::fs::File;
use std::io::{self, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};

use super::pause::{assert_requested, run, wait_until};
use super::restore::{Text, ended, letters_config, memory_file, paused_during_the_start};
use super::*;
use crate::clock::{ClockError, GuestTime, LONG_STOP, host_clock};
use crate::restore::VmNotRestored;
use crate::save::SaveFiles;
use crate::saved::SavedState;
use crate::vmgenid::OnRestore;

const TIMEOUT: Duration = Duration::from_secs(120);
const SECOND: Duration = Duration::from_secs(1);

struct Guest {
    text: Text,
    /// The times of [`Event::LongStop`].
    warnings: Receiver<Duration>,
}

fn guest() -> (Guest, Config) {
    let text = Text::default();
    let mut config = letters_config(&text);
    let (sender, warnings) = channel();
    config.on_event = Box::new(move |_, event| {
        if let Event::LongStop { stopped } = event {
            let _ = sender.send(stopped);
        }
    });
    (Guest { text, warnings }, config)
}

impl Guest {
    fn wait_until_it_runs(&self) {
        let before = self.text.len();
        wait_until("the guest runs", || self.text.len() > before + 100);
    }
}

fn restore(
    config: Config,
    state: SavedState,
    ram: &File,
    time: GuestTime,
) -> Result<Machine, MachineError> {
    let saved = SavedVm {
        state,
        ram,
        generation_id: OnRestore::Keep,
        waits: false,
        time,
    };
    Machine::restore(Host::open().unwrap(), config, saved, &|| false)
}

/// As if the VM had been paused for longer.
fn lengthen_stop(handle: &MachineHandle, by: Duration) {
    let state = handle.0.lock();
    state.announced_vcpus().unwrap().lengthen_stop(by);
}

/// Saves the VM, and returns also how long its guest has been stopped.
fn save(handle: &MachineHandle, ram: &File) -> (SavedState, Duration) {
    let file = memory_file();
    let files = SaveFiles { state: &file, ram };
    handle.save(&files, TIMEOUT, &|| false).unwrap();
    let state = SavedState::read_from_file(&file).unwrap();
    let stopped = state.contents.clocks.stopped();
    (state, stopped)
}

/// What a pause at this moment would find.
fn stop_time(handle: &MachineHandle) -> Duration {
    let state = handle.0.lock();
    state.announced_vcpus().unwrap().stop_time()
}

/// How long that takes depends on the host, because the time in devices does not count.
fn wait_until_the_stop_is_over(handle: &MachineHandle) {
    wait_until("the guest has run for long enough", || {
        thread::sleep(SECOND / 20);
        stop_time(handle) < SECOND
    });
}

/// As if the save was earlier.
fn age(state: &mut SavedState, by: Duration) {
    state.contents.clocks.real_time = host_clock(libc::CLOCK_REALTIME) - by.as_nanos() as u64;
}

#[test]
fn every_part_of_a_stop_counts() {
    let begin = Instant::now();
    let ram = memory_file();
    let check = |stopped: Duration, least: Duration| {
        // The rest is the time that the test needs.
        let range = least..=least + begin.elapsed();
        assert!(range.contains(&stopped), "{stopped:?} {range:?}");
    };

    let (first, config) = guest();
    let machine = Machine::new(Host::open().unwrap(), config).unwrap();
    let handle = machine.handle();
    let result = run(machine);
    first.wait_until_it_runs();
    handle.pause(TIMEOUT).unwrap();
    lengthen_stop(&handle, SECOND * 300);
    let (_, stopped) = save(&handle, &ram);
    check(stopped, SECOND * 300);
    // The VM is still paused.
    lengthen_stop(&handle, SECOND * 100);
    let (mut state, again) = save(&handle, &ram);
    assert!(again > stopped + SECOND * 100, "{again:?} {stopped:?}");
    check(again, SECOND * 400);
    handle.end();
    assert_requested(&result);
    assert_eq!(first.warnings.try_iter().count(), 0);

    // The guest does not run here.
    age(&mut state, SECOND * 50);
    let (second, config) = guest();
    let machine = restore(config, state, &ram, GuestTime::REAL).unwrap();
    let handle = machine.handle();
    let result = paused_during_the_start(machine);
    let (mut state, stopped) = save(&handle, &ram);
    check(stopped, SECOND * 450);
    handle.end();
    ended(&result);
    assert_eq!(second.warnings.try_iter().count(), 0);

    // Each part is shorter than the limit, but not the sum.
    age(&mut state, SECOND * 151);
    let error = restore(guest().1, state.clone(), &ram, GuestTime::REAL).err();
    let Some(MachineError::NotRestored(VmNotRestored::Clocks(ClockError::TooLong {
        passed,
        stopped: before,
        max,
    }))) = error
    else {
        panic!("{error:?}");
    };
    assert_eq!((before, max), (stopped, LONG_STOP));
    check(passed, SECOND * 151);

    // The time of the save does not add anything.
    let (third, config) = guest();
    let machine = restore(config, state, &ram, GuestTime::Saved).unwrap();
    let handle = machine.handle();
    let result = paused_during_the_start(machine);
    let (_, stopped) = save(&handle, &ram);
    check(stopped, SECOND * 450);
    lengthen_stop(&handle, SECOND * 200);
    handle.resume(TIMEOUT).unwrap();
    let warning = third.warnings.recv_timeout(TIMEOUT).unwrap();
    check(warning, SECOND * 650);
    // All of it is over when the guest has run for long enough.
    wait_until_the_stop_is_over(&handle);
    let last = Instant::now();
    handle.pause(TIMEOUT).unwrap();
    let (_, stopped) = save(&handle, &ram);
    // The serial port can have had the vCPU for a moment before.
    assert!(stopped <= last.elapsed() + SECOND, "{stopped:?}");
    handle.resume(TIMEOUT).unwrap();
    third.wait_until_it_runs();
    handle.end();
    ended(&result);
    assert_eq!(third.warnings.try_iter().count(), 0);
}

/// Nobody can refuse to let a guest continue only because it was stopped for long, so whoever does
/// that has to know it.
#[test]
fn a_guest_that_continues_after_a_long_stop_is_a_warning() {
    /// More than a busy host needs for the test.
    const SPARE: Duration = Duration::from_secs(300);
    let (first, config) = guest();
    let machine = Machine::new(Host::open().unwrap(), config).unwrap();
    let handle = machine.handle();
    let result = run(machine);
    first.wait_until_it_runs();
    handle.pause(TIMEOUT).unwrap();
    let ram = memory_file();
    let (mut state, _) = save(&handle, &ram);
    // The save does not end the stop.
    for (by, count) in [(LONG_STOP - SPARE, 0), (LONG_STOP, 1)] {
        lengthen_stop(&handle, by);
        handle.resume(TIMEOUT).unwrap();
        first.wait_until_it_runs();
        // This also waits until the control thread has sent the events.
        handle.pause(TIMEOUT).unwrap();
        assert_eq!(first.warnings.try_iter().count(), count);
    }
    // The guest of a reset is another one, and has missed nothing.
    lengthen_stop(&handle, LONG_STOP);
    handle.reset().unwrap();
    wait_until("the next VM is paused", || {
        let state = handle.0.lock();
        state.statistics.count == 1 && state.announced_vcpus().is_some()
    });
    handle.resume(TIMEOUT).unwrap();
    first.wait_until_it_runs();
    handle.end();
    assert_requested(&result);
    assert_eq!(first.warnings.try_iter().count(), 0);

    // At a restore, whether somebody has asked for the time or not.
    let any = GuestTime::Real { max: Duration::MAX };
    for (before, after, time, is_long) in [
        (LONG_STOP + SECOND, Duration::ZERO, GuestTime::Saved, true),
        (LONG_STOP - SPARE, LONG_STOP, GuestTime::Saved, false),
        (LONG_STOP / 2, LONG_STOP / 2 + SECOND, any, true),
        (LONG_STOP - SPARE, Duration::ZERO, GuestTime::REAL, false),
    ] {
        age(&mut state, after);
        state.contents.clocks.set_stopped(before);
        let (guest, config) = guest();
        let machine = restore(config, state.clone(), &ram, time).unwrap();
        let handle = machine.handle();
        let result = run(machine);
        guest.wait_until_it_runs();
        handle.end();
        assert_requested(&result);
        let warnings: Vec<_> = guest.warnings.try_iter().collect();
        assert_eq!(warnings.len(), usize::from(is_long), "{before:?} {time:?}");
        assert!(warnings.iter().all(|w| *w > LONG_STOP));
    }
}

/// Whoever gets the events knows then which guest continues. This is documented for the management
/// API too.
#[test]
fn the_warning_is_the_last_event_of_a_guest_that_continues() {
    let machine = |restored: Option<(SavedState, &File)>| {
        let text = Text::default();
        let mut config = letters_config(&text);
        let (sender, events) = channel();
        config.on_event = Box::new(move |_, event| {
            if !matches!(
                event,
                Event::HugePagesMissing(_) | Event::HugePagesUnknown(_)
            ) {
                let _ = sender.send(event);
            }
        });
        let host = Host::open().unwrap();
        let machine = match restored {
            None => Machine::new(host, config),
            Some((state, ram)) => {
                let saved = SavedVm {
                    state,
                    ram,
                    generation_id: OnRestore::New,
                    waits: false,
                    time: GuestTime::Saved,
                };
                Machine::restore(host, config, saved, &|| false)
            }
        };
        (machine.unwrap(), text, events)
    };
    let events_until_the_warning = |events: &Receiver<Event>| {
        let mut all = Vec::new();
        while !matches!(all.last(), Some(Event::LongStop { .. })) {
            all.push(events.recv_timeout(TIMEOUT).unwrap());
        }
        all
    };

    let (first, text, events) = machine(None);
    let handle = first.handle();
    let result = run(first);
    wait_until("the guest runs", || text.len() > 100);
    let ram = memory_file();
    let (mut state, _) = save(&handle, &ram);
    lengthen_stop(&handle, LONG_STOP);
    handle.resume(TIMEOUT).unwrap();
    let all = events_until_the_warning(&events);
    assert!(
        matches!(
            &all[..],
            [
                Event::NewGenerationId(_),
                Event::Started { .. },
                Event::Paused,
                Event::Resumed,
                Event::LongStop { .. }
            ]
        ),
        "{all:?}"
    );
    handle.end();
    assert_requested(&result);

    state.contents.clocks.set_stopped(LONG_STOP);
    let (second, _, events) = machine(Some((state, &ram)));
    let handle = second.handle();
    let result = run(second);
    let all = events_until_the_warning(&events);
    assert!(
        matches!(
            &all[..],
            [
                Event::Restored(_),
                Event::NewGenerationId(_),
                Event::Started { .. },
                Event::LongStop { .. }
            ]
        ),
        "{all:?}"
    );
    handle.end();
    assert_requested(&result);
}

/// Counts what the guest writes before it can wait for the lock of the text.
struct Counted(Text, Arc<AtomicUsize>);

impl Write for Counted {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.1.fetch_add(data.len(), Ordering::SeqCst);
        self.0.write(data)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The other vCPU answers each time and runs again, but the guest has not noticed the stop as long
/// as one of them has not run.
#[test]
fn a_blocked_vcpu_does_not_end_the_stop() {
    let (guest, mut config) = guest();
    config.topology = Topology::one_package(2);
    let begun = Arc::new(AtomicUsize::new(0));
    config.serial = Box::new(Counted(guest.text.clone(), begun.clone()));
    let (sender, events) = channel();
    config.on_event = Box::new(move |_, event| {
        if matches!(
            event,
            Event::Paused | Event::Resumed | Event::LongStop { .. }
        ) {
            let _ = sender.send(event);
        }
    });
    let machine = Machine::new(Host::open().unwrap(), config).unwrap();
    let handle = machine.handle();
    let result = run(machine);
    guest.wait_until_it_runs();
    // What it has done before the first pause does not count after it.
    lengthen_stop(&handle, SECOND * 300);
    wait_until_the_stop_is_over(&handle);
    // The serial port cannot write now.
    let text = guest.text.0.lock().unwrap();
    let pause = || {
        let late = handle.pause(Duration::from_millis(50)).unwrap_err();
        let OperationError::TimedOut(LateAnswer::Vcpus(ids)) = &late else {
            panic!("{late}");
        };
        assert!(ids.contains(&0), "{late}");
    };
    // A pause that fails only because the host is busy would let the vCPU begin to run after it.
    wait_until("the serial port blocks the vCPU", || {
        begun.load(Ordering::SeqCst) > text.len()
    });
    let blocked = Instant::now();
    thread::sleep(SECOND / 2);
    pause();
    // The guest has run before, so this stop begins with the access.
    let least = blocked.elapsed();
    let stopped = stop_time(&handle);
    assert!(stopped >= least && stopped < SECOND * 300, "{stopped:?}");
    lengthen_stop(&handle, SECOND * 300);
    for _ in 0..2 {
        // Long enough for a guest that runs.
        thread::sleep(SECOND + SECOND / 10);
        pause();
        let stopped = stop_time(&handle);
        assert!(stopped > SECOND * 300, "{stopped:?}");
    }
    // The user has to know it, although no pause was complete and none has ended.
    assert_eq!(events.try_iter().count(), 0);
    lengthen_stop(&handle, LONG_STOP);
    pause();
    let event = events.recv_timeout(TIMEOUT).unwrap();
    assert!(matches!(event, Event::LongStop { .. }), "{event:?}");
    drop(text);
    guest.wait_until_it_runs();
    wait_until_the_stop_is_over(&handle);
    handle.end();
    assert_requested(&result);
    assert_eq!(events.try_iter().count(), 0);
}

/// Stops the vCPU at some of its writes.
#[derive(Clone)]
struct Gate(Arc<(Mutex<GateState>, Condvar)>);

struct GateState {
    begun: usize,
    /// How many writes can end, or `None` for all.
    allowed: Option<usize>,
}

impl Write for Gate {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let (state, changed) = &*self.0;
        let mut state = state.lock().unwrap();
        state.begun += 1;
        let number = state.begun;
        changed.notify_all();
        let is_blocked = |state: &mut GateState| state.allowed.is_some_and(|a| number > a);
        drop(changed.wait_while(state, is_blocked).unwrap());
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Gate {
    fn open() -> Self {
        let state = GateState {
            begun: 0,
            allowed: None,
        };
        Self(Arc::new((Mutex::new(state), Condvar::new())))
    }

    /// Lets only the next `count` writes pass that have not begun yet, or that wait now.
    fn allow(&self, count: Option<usize>) {
        let (state, changed) = &*self.0;
        let mut state = state.lock().unwrap();
        let passed = state.begun.min(state.allowed.unwrap_or(usize::MAX));
        state.allowed = count.map(|count| passed + count);
        changed.notify_all();
    }

    fn wait_until_it_blocks(&self) {
        let (state, changed) = &*self.0;
        let is_free = |s: &mut GateState| s.allowed.is_none_or(|allowed| s.begun <= allowed);
        let state = state.lock().unwrap();
        let (_state, result) = changed.wait_timeout_while(state, TIMEOUT, is_free).unwrap();
        assert!(!result.timed_out());
    }
}

/// Saves a VM whose vCPU waits at the gate. It leaves the device only after the request.
fn save_at(gate: &Gate, handle: &MachineHandle, ram: &File) -> (SavedState, Duration) {
    thread::scope(|scope| {
        let result = scope.spawn(|| save(handle, ram));
        wait_until("the save begins", || handle.0.lock().hold == Hold::Wanted);
        gate.allow(None);
        result.join().unwrap()
    })
}

/// The guest has begun to run, but a device has the vCPU soon, and has it for longer than a guest
/// has to run. So the guest has not noticed the stop. In the second kind of round, the vCPU has left
/// the device again, and has run for a moment.
#[test]
fn a_device_that_stops_a_vcpu_after_a_pause_does_not_end_the_stop() {
    const LONG: Duration = Duration::from_secs(500);
    const BLOCKED: Duration = Duration::from_millis(1200);
    for vcpus in [1, 2] {
        let configured = |gate: &Gate| {
            let mut config = guest().1;
            config.topology = Topology::one_package(vcpus);
            config.serial = Box::new(gate.clone());
            config
        };
        let gate = Gate::open();
        // The guest is blocked as soon as it runs.
        let block = |gate: &Gate, handle: &MachineHandle, leaves: bool| {
            gate.allow(Some(0));
            handle.resume(TIMEOUT).unwrap();
            gate.wait_until_it_blocks();
            thread::sleep(BLOCKED);
            if leaves {
                gate.allow(Some(1));
                gate.wait_until_it_blocks();
            }
        };
        let ram = memory_file();
        let machine = Machine::new(Host::open().unwrap(), configured(&gate)).unwrap();
        let handle = machine.handle();
        let result = run(machine);
        wait_until("the guest runs", || gate.0.0.lock().unwrap().begun > 100);
        handle.pause(TIMEOUT).unwrap();
        let mut saved = None;
        for leaves in [false, true, false] {
            lengthen_stop(&handle, LONG);
            let begin = Instant::now();
            block(&gate, &handle, leaves);
            let (state, stopped) = save_at(&gate, &handle, &ram);
            let range = LONG + BLOCKED..LONG + begin.elapsed() + SECOND * 100;
            assert!(range.contains(&stopped), "{vcpus} {leaves} {stopped:?}");
            // Each round begins again, also after a guest that has run.
            handle.resume(TIMEOUT).unwrap();
            wait_until_the_stop_is_over(&handle);
            handle.pause(TIMEOUT).unwrap();
            assert!(stop_time(&handle) < SECOND * 100);
            saved = Some((state, stopped));
        }

        // The guest of a reset has missed only what comes after its start.
        lengthen_stop(&handle, LONG);
        handle.reset().unwrap();
        wait_until("the next VM is paused", || {
            let state = handle.0.lock();
            state.statistics.count == 1 && state.announced_vcpus().is_some()
        });
        let begin = Instant::now();
        block(&gate, &handle, true);
        let (_, stopped) = save_at(&gate, &handle, &memory_file());
        let range = BLOCKED..=begin.elapsed();
        assert!(range.contains(&stopped), "{vcpus} {stopped:?} {range:?}");
        handle.end();
        assert_requested(&result);

        // A restore continues the stop of the saved guest.
        let (state, before) = saved.unwrap();
        let gate = Gate::open();
        gate.allow(Some(0));
        let machine = restore(configured(&gate), state, &ram, GuestTime::Saved).unwrap();
        let handle = machine.handle();
        let begin = Instant::now();
        let result = run(machine);
        gate.wait_until_it_blocks();
        thread::sleep(BLOCKED);
        gate.allow(Some(1));
        gate.wait_until_it_blocks();
        let (_, stopped) = save_at(&gate, &handle, &ram);
        let range = before + BLOCKED..before + begin.elapsed() + SECOND * 100;
        assert!(range.contains(&stopped), "{vcpus} {stopped:?} {range:?}");
        handle.resume(TIMEOUT).unwrap();
        wait_until_the_stop_is_over(&handle);
        handle.end();
        assert_requested(&result);
    }
}

/// The host lets the vCPU wait just when it may run again. It has not run in that time.
#[test]
fn a_late_start_of_a_vcpu_does_not_end_the_stop() {
    const LONG: Duration = Duration::from_secs(500);
    let gate = Gate::open();
    let mut config = guest().1;
    config.serial = Box::new(gate.clone());
    let machine = Machine::new(Host::open().unwrap(), config).unwrap();
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the guest runs", || gate.0.0.lock().unwrap().begun > 100);
    {
        let state = handle.0.lock();
        let vcpus = state.announced_vcpus().unwrap();
        vcpus.delay_begin(SECOND + SECOND / 5);
    }
    let continues = || {
        handle.pause(TIMEOUT).unwrap();
        lengthen_stop(&handle, LONG);
        // It is blocked as soon as it runs.
        gate.allow(Some(0));
        handle.resume(TIMEOUT).unwrap();
        gate.wait_until_it_blocks();
        let stopped = stop_time(&handle);
        gate.allow(None);
        stopped >= LONG
    };
    // The host can also let it wait for a second in KVM_RUN, which nobody can tell from a guest that
    // runs. That does not happen each time.
    assert!((0..5).any(|_| continues()));
    handle.end();
    assert_requested(&result);
}
