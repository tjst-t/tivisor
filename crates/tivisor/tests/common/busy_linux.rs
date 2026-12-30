//! Linux with a process on each of 4 CPUs that uses the clocks, the random numbers and the serial
//! port, and files to save it to.

#![allow(dead_code, reason = "no test file uses everything")]

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::FromRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tivisor::bus::{ConfigChange, Device};
use tivisor::control::Event;
use tivisor::host::Host;
use tivisor::linux::Kernel;
use tivisor::machine::{
    BootSource, Config, DeviceError, End, Machine, MachineError, MachineHandle,
};
use tivisor::pci::PciRoot;
use tivisor::topology::Topology;
use tivisor::virtio::VirtioPci;
use tivisor::vm::{RamAllocation, Vm};

use super::boot::{cpio_files, elf, has_no_problems, kernel, program_output, virtio_rng_module};
use super::remote::{Output, TIMEOUT};
use super::{linux_events, stuck, wait};

pub const VCPUS: u32 = 4;
pub const SLOT: u8 = 3;

// Loads the driver, and starts a process on each of 4 CPUs. Each reads random numbers, sleeps for a
// millisecond and prints its letter, forever. If a system call fails, the process prints an `X`
// and stops. The first process also reads [`ORDERS`], which can end the VM.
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
    "mov eax, 172", // iopl
    "mov edi, 3",
    "call 4f",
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
    "test ebx, ebx",
    "jnz 3b",
    "mov edx, 0x5f0",
    "in al, dx",
    "mov edx, 0x1234567", // LINUX_REBOOT_CMD_RESTART
    "cmp al, 1",
    "je 8f",
    "mov edx, 0x4321fedc", // LINUX_REBOOT_CMD_POWER_OFF
    "cmp al, 2",
    "jne 3b",
    "8: mov eax, 169", // reboot
    "mov edi, 0xfee1dead",
    "mov esi, 672274793",
    "call 4f",
    "ud2",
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

/// The port that tells the guest what to do. Without the device, it reads as 0xff.
pub const ORDERS: u16 = 0x5f0;
pub const RESTART: u8 = 1;
pub const POWER_OFF: u8 = 2;

/// The guest follows each order once.
#[derive(Default)]
pub struct Orders(AtomicU8);

impl Orders {
    pub fn give(&self, order: u8) {
        self.0.store(order, Ordering::SeqCst);
    }
}

impl Device for Orders {
    fn read(&self, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
        data.fill(self.0.swap(0, Ordering::SeqCst));
        None
    }
    fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

/// Adds the only device that the guest needs.
pub fn add_rng(vm: &Vm, root: &mut PciRoot) -> Result<(), DeviceError> {
    root.add(SLOT, VirtioPci::rng(vm)?)?;
    Ok(())
}

/// The VM of [`Guest`], without anybody who receives the events.
pub fn config(ram: u64, output: &Output) -> Config {
    let topology = Topology::one_package(VCPUS);
    let files: [(&str, &[u8]); 2] = [
        ("init", &elf(busy_init())),
        ("virtio-rng", &virtio_rng_module()),
    ];
    let boot = BootSource::Kernel(Kernel {
        image: kernel(),
        initramfs: cpio_files(&files),
        command_line: b"console=ttyS0 panic=-1".to_vec(),
    });
    let mut config = Config::new(topology, ram, boot, Duration::ZERO);
    config.serial = Box::new(output.clone());
    config.add_devices = Box::new(|vm, root, _| add_rng(vm, root));
    config
}

pub struct Guest {
    pub handle: MachineHandle,
    pub output: Output,
    events: Receiver<Event>,
    pub thread: JoinHandle<Result<End, MachineError>>,
}

impl Guest {
    /// If `fills_ram`, every page of the RAM is used from the start.
    pub fn new(ram: u64, fills_ram: bool) -> Self {
        Self::with_allocation(ram, fills_ram, RamAllocation::default())
    }

    /// The same with this kind of pages.
    pub fn with_allocation(ram: u64, fills_ram: bool, allocation: RamAllocation) -> Self {
        let output = Output::default();
        let (sender, events) = channel();
        let mut config = config(ram, &output);
        config.ram_allocation = allocation;
        config.add_devices = Box::new(move |vm, root, _| {
            if fills_ram {
                for page in (1 << 20..ram).step_by(4096) {
                    vm.write_ram(page + 0x800, &[0x5a; 8])?;
                }
            }
            add_rng(vm, root)
        });
        config.on_event = Box::new(move |_, event| {
            // Two of them depend on the host.
            use Event::{ClockNotShared, HugePagesMissing, NewGenerationId, Started};
            if !matches!(
                event,
                Started { .. } | NewGenerationId(_) | HugePagesMissing(_) | ClockNotShared(_)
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

    pub fn len(&self) -> usize {
        self.output.0.lock().unwrap().len()
    }

    /// As the function of the same name.
    pub fn wait_for_all_cpus(&self, from: usize) {
        wait_for_all_cpus(&self.output, from, || format!("{:?}", self.handle.result()));
    }

    pub fn end(self) {
        let text = text(&self.output, 0);
        assert!(self.handle.end());
        assert_eq!(wait::join(self.thread, TIMEOUT).unwrap(), End::Requested);
        assert_no_problems(&text);
        // Nothing has failed, and each pause has ended.
        let events: Vec<_> = self.events.try_iter().collect();
        let is_pause = |pair: &[Event]| pair == [Event::Paused, Event::Resumed];
        assert!(events.chunks(2).all(is_pause), "{events:?}");
    }
}

/// Waits until the processes on all CPUs have printed something after this position, which can be
/// anywhere, also in the middle of a message of the kernel. Fails if one has had a problem: it stops
/// then, and the others would continue forever. `describe` tells more after a failure.
pub fn wait_for_all_cpus(output: &Output, from: usize, describe: impl Fn() -> String) {
    let (sender, done) = channel();
    let (is_waiting, stop) = channel::<()>();
    let result = thread::scope(|scope| {
        scope.spawn(move || {
            let before = String::from_utf8_lossy(&output.0.lock().unwrap()[..from]).into_owned();
            let before = program_output(&before).len();
            let is_over = || {
                let program = program_output(&text(output, 0));
                let new = program.get(before..).unwrap_or("");
                running(new) == VCPUS as usize || new.contains('X')
            };
            while !is_over() {
                let step = Duration::from_micros(500);
                if stop.recv_timeout(step) != Err(RecvTimeoutError::Timeout) {
                    return;
                }
            }
            let _ = sender.send(());
        });
        let (result, warning) = linux_events::next_or_warning(&done, output, stuck::Silence::new());
        drop(is_waiting);
        if let Some(warning) = warning {
            stuck::print_always(&warning);
        }
        result
    });
    if let Err(e) = result {
        panic!("{e}, {}:\n{}", describe(), text(output, 0));
    }
    let text = text(output, 0);
    assert!(
        !program_output(&text).contains('X'),
        "{}:\n{text}",
        describe()
    );
}

/// Fails if a process or the kernel has had a problem.
pub fn assert_no_problems(text: &str) {
    assert!(!program_output(text).contains('X'), "{text}");
    has_no_problems(text);
}

pub fn text(output: &Output, from: usize) -> String {
    String::from_utf8_lossy(&output.0.lock().unwrap()[from..]).into_owned()
}

/// How many of the processes have printed their letters.
fn running(output: &str) -> usize {
    let letters = output.bytes().filter(|b| (b'a'..b'e').contains(b));
    letters.collect::<BTreeSet<_>>().len()
}

pub struct Files {
    pub state: File,
    pub ram: File,
    /// Is removed at the end, because the files contain what the guest had in RAM.
    pub directory: Option<PathBuf>,
}

impl Files {
    /// Files that are only in memory.
    pub fn in_memory() -> Self {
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

    pub fn on_disk() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("tivisor-save-{}-{number}", std::process::id());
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
