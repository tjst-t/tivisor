//! The VM Generation ID of a whole machine: what changes it, and what the guest and the operator
//! learn about that (S-A7, S-L6).

use std::fs::File;
use std::sync::mpsc::{Receiver, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tivisor::clock::GuestTime;
use tivisor::control::Event;
use tivisor::host::Host;
use tivisor::linux::Kernel;
use tivisor::machine::{
    BootSource, Config, End, Machine, MachineError, MachineHandle, SavedVm, VmState,
};
use tivisor::save::SaveFiles;
use tivisor::saved::SavedState;
use tivisor::topology::Topology;
use tivisor::vmgenid::{GenerationId, OnRestore};

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/busy_linux.rs"]
mod busy_linux;
#[path = "common/generation.rs"]
mod generation;
#[path = "common/linux_events.rs"]
mod linux_events;
#[path = "common/ram_file.rs"]
mod ram_file;
#[path = "common/remote.rs"]
mod remote;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/wait.rs"]
mod wait;
use boot::{has_no_problems, kernel, program_output};
use busy_linux::{Files, text};
use generation::{RESEEDED, generation_initramfs};
use remote::{Output, TIMEOUT};

const READY: &str = "TiVisor: ready.\r\n";
const PRESSED: &str = "TiVisor: pressed.\r\n";

fn host() -> Host {
    Host::open().expect("these tests need a host that passes `tivisor check`")
}

/// The value in the saved RAM, where the ACPI tables tell the guest to look.
fn saved_id(files: &Files) -> GenerationId {
    let mut bytes = [0; 16];
    ram_file::read(&files.ram, 0xd_f010, &mut bytes);
    GenerationId::from_bytes(bytes)
}

/// Waits until `done` returns true for the output. The guest prints something soon, or has failed.
#[track_caller]
fn wait_for_output(output: &Output, what: &str, done: impl Fn(&str) -> bool + Send) {
    let (sender, seen) = channel();
    let (is_waiting, stop) = channel::<()>();
    let result = thread::scope(|scope| {
        scope.spawn(move || {
            while !done(&text(output, 0)) {
                let step = stop.recv_timeout(Duration::from_millis(1));
                if step != Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                    return;
                }
            }
            let _ = sender.send(());
        });
        let (result, _) = linux_events::next_or_warning(&seen, output, stuck::Silence::new());
        drop(is_waiting);
        result
    });
    assert!(result.is_ok(), "waited for {what}:\n{}", text(output, 0));
}

struct Guest {
    handle: MachineHandle,
    output: Output,
    /// [`Event::Started`] is `None`.
    events: Receiver<(u64, Option<GenerationId>)>,
    /// By how much the clocks were advanced at the restore.
    advanced: Receiver<Duration>,
    thread: JoinHandle<Result<End, MachineError>>,
}

impl Guest {
    fn new(create: impl FnOnce(Config) -> Machine) -> Self {
        let boot = BootSource::Kernel(Kernel {
            image: kernel(),
            initramfs: generation_initramfs(),
            command_line: b"console=ttyS0 panic=-1".to_vec(),
        });
        let mut config = Config::new(Topology::one_package(2), 256 << 20, boot, Duration::ZERO);
        let output = Output::default();
        config.serial = Box::new(output.clone());
        let (sender, events) = channel();
        let (tell_advanced, advanced) = channel();
        config.on_event = Box::new(move |boot, event| {
            if let Event::Restored(restored) = &event {
                let _ = tell_advanced.send(restored.advanced);
            }
            let _ = match event {
                Event::NewGenerationId(id) => sender.send((boot, Some(id))),
                Event::Started { .. } => sender.send((boot, None)),
                _ => Ok(()),
            };
        });
        let mut machine = create(config);
        let handle = machine.handle();
        let thread = thread::spawn(move || machine.run());
        Self {
            handle,
            output,
            events,
            advanced,
            thread,
        }
    }

    fn started() -> Self {
        let guest = Self::new(|config| Machine::new(host(), config).unwrap());
        guest.wait_for(READY, 1);
        guest
    }

    /// A restored VM that runs.
    fn restored(state: SavedState, ram: &File, generation_id: OnRestore) -> Self {
        Self::restored_from(SavedVm {
            state,
            ram,
            generation_id,
            waits: false,
            time: GuestTime::Saved,
        })
    }

    fn restored_from(saved: SavedVm<'_>) -> Self {
        let waits = saved.waits;
        let guest = Self::new(|config| Machine::restore(host(), config, saved, &|| false).unwrap());
        if waits {
            let start = Instant::now();
            while guest.handle.state() != VmState::Prepared {
                assert!(start.elapsed() < TIMEOUT, "the VM is not ready");
                thread::sleep(Duration::from_millis(1));
            }
            // Whoever stores the value slowly does it now, because the clocks do not go yet (S-A7).
            let id = guest.id();
            assert_eq!(guest.events(), []);
            guest.handle.resume(TIMEOUT).unwrap();
            assert_eq!(guest.id(), id);
        }
        // It is running before that, but the power button does not work yet.
        let start = Instant::now();
        while !guest.handle.has_started() {
            assert!(start.elapsed() < TIMEOUT, "the VM does not start");
            thread::sleep(Duration::from_millis(1));
        }
        guest
    }

    fn count(&self, line: &str) -> usize {
        text(&self.output, 0).matches(line).count()
    }

    #[track_caller]
    fn wait_for(&self, line: &str, count: usize) {
        // A message of the kernel can be anywhere in the output of the program.
        let all = |text: &str| match line {
            RESEEDED => text.matches(line).count(),
            _ => program_output(text).matches(line).count(),
        };
        wait_for_output(&self.output, line, |text| all(text) >= count);
    }

    /// Waits until Linux has handled everything that has happened until now.
    #[track_caller]
    fn settle(&self, presses: usize) {
        // The button uses the same interrupt and the same thread of Linux, one after the other.
        self.handle.press_power_button().unwrap();
        self.wait_for(PRESSED, presses);
    }

    fn events(&self) -> Vec<(u64, Option<GenerationId>)> {
        self.events.try_iter().collect()
    }

    fn id(&self) -> GenerationId {
        self.handle.generation_id().unwrap()
    }

    /// Saves the VM, and lets it continue. Returns the value that the guest has.
    fn save(&self, files: &Files) -> GenerationId {
        let Files { state, ram, .. } = files;
        let result = self
            .handle
            .save(&SaveFiles { state, ram }, TIMEOUT, &|| false);
        result.unwrap();
        self.handle.resume(TIMEOUT).unwrap();
        saved_id(files)
    }

    fn end(self) {
        assert!(self.handle.end());
        assert_eq!(wait::join(self.thread, TIMEOUT).unwrap(), End::Requested);
        has_no_problems(&text(&self.output, 0));
    }
}

/// With the same seed, all of them would create the same keys.
#[test]
fn each_vm_from_the_same_data_gets_new_random_numbers() {
    /// After a longer time, Linux can warn (S-T3).
    const MISSED: Duration = Duration::from_secs(5);
    let files = Files::in_memory();
    let guest = Guest::started();
    let first = guest.id();
    assert_eq!(guest.events(), [(0, Some(first)), (0, None)]);
    assert_eq!(guest.save(&files), first);
    guest.settle(1);
    assert_eq!(guest.count(RESEEDED), 0);
    let state = SavedState::read_from_file(&files.state).unwrap();
    guest.end();

    // The time that the guest gets, and whether it waits, change nothing about the value.
    let ways = [
        (GuestTime::Saved, false),
        (GuestTime::REAL, false),
        (GuestTime::Saved, true),
    ];
    let guests = ways.map(|(time, waits)| {
        let mut state = state.clone();
        if time != GuestTime::Saved {
            // As if the save was older.
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            let saved = now - MISSED;
            state.contents.clocks.real_time = saved.as_nanos() as u64;
        }
        let guest = Guest::restored_from(SavedVm {
            state,
            ram: &files.ram,
            generation_id: OnRestore::New,
            waits,
            time,
        });
        let advanced = guest.advanced.try_recv().unwrap();
        match time {
            GuestTime::Saved => assert_eq!(advanced, Duration::ZERO),
            GuestTime::Real { .. } => assert!(advanced >= MISSED, "{advanced:?}"),
        }
        guest
    });
    let mut ids = vec![first];
    for guest in guests {
        // First what fails at once.
        let id = guest.id();
        assert!(!ids.contains(&id), "{ids:?}, {id:?}");
        assert_eq!(guest.events(), [(0, Some(id)), (0, None)]);
        guest.wait_for(RESEEDED, 1);
        ids.push(id);

        // None of this is a copy.
        let files = Files::in_memory();
        guest.handle.pause(TIMEOUT).unwrap();
        guest.handle.resume(TIMEOUT).unwrap();
        assert_eq!(guest.save(&files), id);
        guest.settle(1);
        assert_eq!(guest.count(RESEEDED), 1);
        assert_eq!(guest.handle.reset(), Ok(1));
        guest.wait_for(READY, 1);
        guest.settle(2);
        assert_eq!((guest.id(), guest.save(&files)), (id, id));
        assert_eq!(guest.count(RESEEDED), 1);
        assert_eq!(guest.events(), [(1, None)]);

        // The value of the reset is also the one that Linux compares.
        let new = GenerationId::random().unwrap();
        guest.handle.change_generation_id(new).unwrap();
        guest.wait_for(RESEEDED, 2);
        guest.settle(3);
        assert_eq!((guest.id(), guest.save(&files)), (new, new));
        assert_eq!(guest.count(RESEEDED), 2);
        assert_eq!(guest.events(), [(1, Some(new))]);
        guest.end();
    }
}

#[test]
fn whoever_restores_a_vm_can_choose_the_value() {
    let files = Files::in_memory();
    let guest = Guest::started();
    let first = guest.save(&files);
    let state = SavedState::read_from_file(&files.state).unwrap();
    guest.end();
    let other = GenerationId::random().unwrap();
    for (choice, id, is_new) in [
        (OnRestore::Keep, first, false),
        (OnRestore::Set(other), other, true),
    ] {
        let guest = Guest::restored(state.clone(), &files.ram, choice);
        if is_new {
            guest.wait_for(RESEEDED, 1);
        }
        guest.settle(1);
        assert_eq!(guest.count(RESEEDED), usize::from(is_new), "{choice:?}");
        let mut events = guest.events();
        assert_eq!(events.pop(), Some((0, None)));
        let expected = is_new.then_some((0, Some(id)));
        assert_eq!(events, Vec::from_iter(expected), "{choice:?}");
        let files = Files::in_memory();
        assert_eq!((guest.id(), guest.save(&files)), (id, id), "{choice:?}");
        guest.handle.reset().unwrap();
        guest.wait_for(READY, 1);
        assert_eq!((guest.id(), guest.save(&files)), (id, id), "{choice:?}");
        guest.end();
    }
}

// Sends letters to the serial port as fast as possible.
machine_code!(sends, "mov edx, 0x3f8", "1: out dx, al", "jmp 1b");

/// Whoever stores the value must be able to do that first. A guest could otherwise use the value,
/// and the VM could start again without it after a power failure.
#[test]
fn the_guest_waits_until_the_new_value_is_stored() {
    let files = Files::in_memory();
    let (sender, results) = channel();
    let config = || {
        let boot = BootSource::Kernel(Kernel::new(boot::bzimage(sends())));
        let mut config = Config::new(Topology::one_package(1), 32 << 20, boot, Duration::ZERO);
        let output = Output::default();
        config.serial = Box::new(output.clone());
        let (seen, sender) = (output.clone(), sender.clone());
        config.on_event = Box::new(move |_, event| {
            if let Event::NewGenerationId(id) = event {
                // A guest that does not wait would send much in this time.
                thread::sleep(Duration::from_millis(300));
                let len = seen.0.lock().unwrap().len();
                let _ = sender.send((id, len));
            }
        });
        (config, output)
    };
    let check = |mut machine: Machine, output: &Output, saves: bool| {
        let handle = machine.handle();
        let thread = thread::spawn(move || machine.run());
        let result = results.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(result, (handle.generation_id().unwrap(), 0));
        wait_for_output(output, "the guest", |text| !text.is_empty());
        if saves {
            let Files { state, ram, .. } = &files;
            let saved = handle.save(&SaveFiles { state, ram }, TIMEOUT, &|| false);
            saved.unwrap();
        }
        assert!(handle.end());
        wait::join(thread, TIMEOUT).unwrap();
    };
    let (new, output) = config();
    check(Machine::new(host(), new).unwrap(), &output, true);
    let (new, output) = config();
    let saved = SavedVm {
        state: SavedState::read_from_file(&files.state).unwrap(),
        ram: &files.ram,
        generation_id: OnRestore::New,
        waits: false,
        time: GuestTime::Saved,
    };
    let machine = Machine::restore(host(), new, saved, &|| false).unwrap();
    check(machine, &output, false);
}
