//! Saves a machine in which Linux runs, again and again (S-L1).
//!
//! `cargo test` runs a short version. To run the long one:
//!
//! ```text
//! cargo test --release --test save -- --ignored --nocapture
//! ```

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek};
use std::os::fd::FromRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;

use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tivisor::address_map::AddressMap;
use tivisor::blockers::IO_LIMIT;
use tivisor::control::Event;
use tivisor::host::Host;
use tivisor::machine::{Config, End, Machine, MachineError, MachineHandle, VmState};
use tivisor::save::{SaveFiles, SaveTimes, Saved};
use tivisor::saved::SavedState;
use tivisor::topology::Topology;
use tivisor::virtio::{DeviceThread, VirtioPci};
use tivisor::vm::VmBuilder;

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/linux_events.rs"]
mod linux_events;
#[path = "common/measure.rs"]
mod measure;
#[path = "common/remote.rs"]
mod remote;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/wait.rs"]
mod wait;
use boot::{cpio_files, elf, has_no_problems, kernel, program_output, virtio_rng_module};
use remote::{Output, TIMEOUT};

const VCPUS: u32 = 4;
const SLOT: u8 = 3;

// Loads the driver, and starts a process on each of 4 CPUs. Each reads random numbers, sleeps for a
// millisecond and prints its letter, forever. If a system call fails, the process prints an `X`
// and stops.
machine_code!(
    busy_init,
    "sub rsp, 4096",
    "mov eax, 83", // mkdir
    "lea rdi, [rip + 20f]",
    "xor esi, esi",
    "syscall",      // may exist
    "mov eax, 165", // mount
    "lea rdi, [rip + 21f]",
    "lea rsi, [rip + 20f]",
    "lea rdx, [rip + 21f]",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "call 4f",
    "mov eax, 2", // open
    "lea rdi, [rip + 22f]",
    "xor esi, esi",
    "call 4f",
    "mov edi, eax",
    "mov eax, 313", // finit_module
    "lea rsi, [rip + 24f]",
    "mov edx, 4", // MODULE_INIT_COMPRESSED_FILE
    "call 4f",
    "mov eax, 2",
    "lea rdi, [rip + 23f]",
    "xor esi, esi",
    "call 4f",
    "mov r12d, eax",
    "mov ebx, 3",
    "1: mov eax, 57", // fork
    "call 4f",
    "test eax, eax",
    "jz 2f",
    "dec ebx",
    "jnz 1b",
    // Each process goes to its CPU.
    "2: mov eax, 1",
    "mov ecx, ebx",
    "shl eax, cl",
    "mov [rsp], rax",
    "mov eax, 203", // sched_setaffinity
    "xor edi, edi",
    "mov esi, 8",
    "mov rdx, rsp",
    "call 4f",
    "lea r13d, [rbx + 0x61]",
    "3: xor eax, eax", // read
    "mov edi, r12d",
    "lea rsi, [rsp + 64]",
    "mov edx, 32",
    "call 4f",
    "mov qword ptr [rsp], 0",
    "mov qword ptr [rsp + 8], 1000000",
    "mov eax, 35", // nanosleep
    "mov rdi, rsp",
    "xor esi, esi",
    "call 4f",
    "mov [rsp], r13",
    "call 5f",
    "jmp 3b",
    // Prints the letter at the stack pointer of the caller.
    "5: mov eax, 1", // write
    "mov edi, 1",
    "lea rsi, [rsp + 8]",
    "mov edx, 1",
    "syscall",
    "ret",
    // Makes a system call.
    "4: syscall",
    "test rax, rax",
    "js 6f",
    "ret",
    "6: mov qword ptr [rsp], 0x58",
    "push rax",
    "call 5b",
    "7: mov eax, 34", // pause
    "syscall",
    "jmp 7b",
    "20: .asciz \"/dev\"",
    "21: .asciz \"devtmpfs\"",
    "22: .asciz \"/virtio-rng\"",
    "23: .asciz \"/dev/hwrng\"",
    "24: .asciz \"\"",
);

struct Guest {
    handle: MachineHandle,
    output: Output,
    events: Receiver<Event>,
    thread: JoinHandle<Result<End, MachineError>>,
}

impl Guest {
    /// If `fills_ram`, every page of the RAM is used from the start.
    fn new(ram: u64, fills_ram: bool) -> Self {
        let output = Output::default();
        let (sender, events) = channel();
        let topology = Topology::one_package(VCPUS);
        let mut config = Config::new(topology, ram, kernel(), Duration::ZERO);
        let files: [(&str, &[u8]); 2] = [
            ("init", &elf(busy_init())),
            ("virtio-rng", &virtio_rng_module()),
        ];
        config.initramfs = cpio_files(&files);
        config.command_line = b"console=ttyS0 panic=-1".to_vec();
        config.serial = Box::new(output.clone());
        config.add_devices = Box::new(move |vm, root, _| {
            if fills_ram {
                for page in (1 << 20..ram).step_by(4096) {
                    vm.write_ram(page + 0x800, &[0x5a; 8])?;
                }
            }
            let thread = DeviceThread::new()?;
            root.add(SLOT, VirtioPci::rng(vm, &thread)?)?;
            Ok(())
        });
        config.on_event = Box::new(move |event| {
            // Two of them depend on the host.
            use Event::{ClockNotShared, HugePagesMissing, Started};
            if !matches!(
                event,
                Started { .. } | HugePagesMissing(_) | ClockNotShared(_)
            ) {
                let _ = sender.send(event);
            }
        });
        let mut machine = Machine::new(Host::open().unwrap(), config).unwrap();
        let handle = machine.handle();
        let thread = thread::spawn(move || machine.run());
        let guest = Self {
            handle,
            output,
            events,
            thread,
        };
        guest.wait_for_all_cpus(0);
        guest
    }

    fn len(&self) -> usize {
        self.output.0.lock().unwrap().len()
    }

    /// Waits until the processes on all CPUs have printed something after this position.
    fn wait_for_all_cpus(&self, from: usize) {
        let output = &self.output;
        let (sender, done) = channel();
        let (is_waiting, stop) = channel::<()>();
        let result = thread::scope(|scope| {
            scope.spawn(move || {
                while running(&text(output, from)) != VCPUS as usize {
                    let step = Duration::from_micros(500);
                    if stop.recv_timeout(step) != Err(RecvTimeoutError::Timeout) {
                        return;
                    }
                }
                let _ = sender.send(());
            });
            let (result, warning) =
                linux_events::next_or_warning(&done, output, stuck::Silence::new());
            drop(is_waiting);
            if let Some(warning) = warning {
                stuck::print_always(&warning);
            }
            result
        });
        let result = result.map_err(|e| format!("{e}, {:?}", self.handle.result()));
        result.unwrap_or_else(|e| panic!("{e}:\n{}", text(output, 0)));
    }

    /// Saves the VM, and checks that it stands still, that the state can be restored, and that all
    /// CPUs and the device go on after it is resumed.
    fn save_and_resume(&self, files: &Files, host: &Host) -> Saved {
        let borrowed = SaveFiles {
            state: &files.state,
            ram: &files.ram,
        };
        let saved = self.handle.save(&borrowed, TIMEOUT, &|| false);
        let saved = saved.unwrap_or_else(|e| panic!("{e}:\n{}", text(&self.output, 0)));
        assert_eq!(self.handle.state(), VmState::Paused);
        assert_eq!(self.handle.blockers(IO_LIMIT), []);
        let before = self.len();
        let mut file = &files.state;
        file.rewind().unwrap();
        let state = SavedState::read_from(file).unwrap();
        assert_eq!(state.id, saved.id);
        assert_restorable(&state, host);
        assert_eq!(self.len(), before);
        self.handle.resume(TIMEOUT).unwrap();
        self.wait_for_all_cpus(before);
        saved
    }

    fn end(self) {
        let text = text(&self.output, 0);
        assert!(self.handle.end());
        assert_eq!(wait::join(self.thread, TIMEOUT).unwrap(), End::Requested);
        assert!(!program_output(&text).contains('X'), "{text}");
        has_no_problems(&text);
        // Nothing has failed, and each pause has ended.
        let events: Vec<_> = self.events.try_iter().collect();
        let is_pause = |pair: &[Event]| pair == [Event::Paused, Event::Resumed];
        assert!(events.chunks(2).all(is_pause), "{events:?}");
    }
}

fn text(output: &Output, from: usize) -> String {
    String::from_utf8_lossy(&output.0.lock().unwrap()[from..]).into_owned()
}

/// How many of the processes have printed their letters.
fn running(text: &str) -> usize {
    let output = program_output(text);
    let letters = output.bytes().filter(|b| (b'a'..b'e').contains(b));
    letters.collect::<BTreeSet<_>>().len()
}

/// A new VM takes everything except for the devices, whose restore `pci_state.rs` tests.
fn assert_restorable(state: &SavedState, host: &Host) {
    let contents = &state.contents;
    let map: &AddressMap = &contents.configuration.addresses;
    let topology = contents.configuration.topology;
    let vm = VmBuilder::new(host, map, topology).unwrap().build();
    let vcpus = vm.create_vcpus_to_restore().unwrap();
    let vcpus = vcpus.prepare(contents.vcpus.clone()).unwrap();
    let vcpus = vcpus.set_clocks(&contents.clocks, Duration::ZERO).unwrap();
    let vcpus = vcpus.finish().unwrap();
    let interrupts = vm.interrupts().stop();
    interrupts.restore(&contents.ioapic, &vcpus).unwrap();
}

struct Files {
    state: File,
    ram: File,
    /// Is removed at the end, because the files contain what the guest had in RAM.
    directory: Option<PathBuf>,
}

impl Files {
    /// Files that are only in memory.
    fn in_memory() -> Self {
        let create = || {
            // SAFETY: the name is a valid string, and the result is a new descriptor.
            unsafe {
                let fd = libc::memfd_create(c"saved".as_ptr(), libc::MFD_CLOEXEC);
                assert!(fd >= 0, "{}", io::Error::last_os_error());
                File::from_raw_fd(fd)
            }
        };
        Self {
            state: create(),
            ram: create(),
            directory: None,
        }
    }

    fn on_disk() -> Self {
        let name = format!("tivisor-save-{}", std::process::id());
        let directory = std::env::temp_dir().join(name);
        fs::create_dir(&directory).unwrap();
        let create = |name| {
            let mut options = OpenOptions::new();
            options.read(true).write(true).create_new(true).mode(0o600);
            options.open(directory.join(name)).unwrap()
        };
        Self {
            state: create("state"),
            ram: create("ram"),
            directory: Some(directory),
        }
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        if let Some(directory) = &self.directory {
            let _ = fs::remove_dir_all(directory);
        }
    }
}

fn save_many_times(count: usize) {
    let guest = Guest::new(256 << 20, false);
    let host = Host::open().unwrap();
    let files = Files::in_memory();
    let mut times = Vec::new();
    let mut corrected = 0;
    for _ in 0..count {
        let saved = guest.save_and_resume(&files, &host);
        corrected += saved.corrected_inputs;
        times.push(saved.times);
    }
    guest.end();
    println!(
        "{count} saves, {corrected} EOIs corrected, {}",
        describe(&times)
    );
}

#[test]
fn linux_goes_on_after_every_save() {
    save_many_times(15);
}

#[test]
#[ignore = "takes minutes"]
fn linux_goes_on_after_every_save_long() {
    save_many_times(1000);
}

/// The middle and the longest time of each part.
fn describe(times: &[SaveTimes]) -> String {
    let part = |name: &str, time: fn(&SaveTimes) -> Duration| {
        let mut times: Vec<_> = times.iter().map(time).collect();
        times.sort_unstable();
        let (middle, longest) = (times[times.len() / 2], times[times.len() - 1]);
        format!("{name}: {middle:.1?}, at most {longest:.1?}")
    };
    [
        part("pause", |t| t.pause),
        part("state", |t| t.state),
        part("RAM", |t| t.ram),
        part("without the RAM", |t| t.pause + t.state),
    ]
    .join("; ")
}

/// How long the guest stands still, with files on the disk of the temporary directory.
#[test]
#[ignore = "only measures"]
fn measure_the_time_of_a_save() {
    if !measure::wanted() {
        return;
    }
    let host = Host::open().unwrap();
    let guest = Guest::new(256 << 20, false);
    for files in [Files::in_memory(), Files::on_disk()] {
        let times: Vec<_> = (0..50)
            .map(|_| guest.save_and_resume(&files, &host).times)
            .collect();
        let used = files.ram.metadata().unwrap().blocks() * 512;
        let place = files.directory.as_ref().map_or("memory", |_| "disk");
        println!("{place}, {} MiB of RAM: {}", used >> 20, describe(&times));
    }
    guest.end();
}

/// How long the operator waits for the end if the RAM is being written.
#[test]
#[ignore = "only measures"]
fn measure_the_end_during_a_save() {
    if !measure::wanted() {
        return;
    }
    let mut times = Vec::new();
    for round in 1..=10 {
        let guest = Guest::new(2 << 30, true);
        let files = Files::on_disk();
        let handle = guest.handle.clone();
        let ram = files.ram.try_clone().unwrap();
        // At another place each time.
        let begin = round * (150 << 20);
        let end = thread::spawn(move || {
            while ram.metadata().unwrap().blocks() * 512 < begin {
                thread::sleep(Duration::from_millis(1));
            }
            let start = Instant::now();
            assert!(handle.end());
            start
        });
        let borrowed = SaveFiles {
            state: &files.state,
            ram: &files.ram,
        };
        let result = guest.handle.save(&borrowed, TIMEOUT, &|| false);
        let start = wait::join(end, TIMEOUT);
        let save = start.elapsed();
        assert!(result.is_err());
        assert_eq!(wait::join(guest.thread, TIMEOUT).unwrap(), End::Requested);
        times.push((save, start.elapsed()));
    }
    for (what, part) in [("save", 0), ("machine", 1)] {
        let mut times: Vec<_> = times.iter().map(|t| [t.0, t.1][part]).collect();
        times.sort_unstable();
        println!(
            "the {what} ended after {:.1?}, at most {:.1?}",
            times[5], times[9]
        );
    }
}
