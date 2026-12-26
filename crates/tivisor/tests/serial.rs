//! Sends to guests through COM1 (docs/spec/04-devices/04-serial.md): to Linux, and to a small guest
//! that is slower than the host.
//!
//! `cargo test` runs a short version. To run the long one:
//!
//! ```text
//! cargo test --release --test serial -- --ignored --nocapture
//! ```

use std::cell::Cell;
use std::fs::File;
use std::os::fd::FromRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tivisor::clock::GuestTime;
use tivisor::host::Host;
use tivisor::isolation::{Isolation, Uses};
use tivisor::linux::Kernel;
use tivisor::machine::{BootSource, Config, End, Machine, MachineHandle, SavedVm, VmState};
use tivisor::save::{SaveError, SaveFiles};
use tivisor::saved::SavedState;
use tivisor::serial::SerialInput;
use tivisor::topology::Topology;
use tivisor::vmgenid::OnRestore;

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/busy_linux.rs"]
mod busy_linux;
#[path = "common/linux_events.rs"]
mod linux_events;
#[path = "common/remote.rs"]
mod remote;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/wait.rs"]
mod wait;
use busy_linux::Files;
use remote::{Output, TIMEOUT};

const RAM: u64 = 256 << 20;
const READY: &[u8] = b"TiVisor: ready.\n";

// Makes the console pass on all bytes as they are, prints that it is ready, and reads nothing for a
// second. Then it sends back whatever it receives, and goes to the next of 4 CPUs after each read.
machine_code!(
    echo_init,
    "sub rsp, 4096",
    "mov eax, 16", // ioctl
    "xor edi, edi",
    "mov esi, 0x5402", // TCSETS
    "lea rdx, [rip + 8f]",
    "call 4f",
    "mov eax, 1", // write
    "mov edi, 1",
    "lea rsi, [rip + 7f]",
    "mov edx, 16",
    "call 4f",
    "mov eax, 35", // nanosleep
    "lea rdi, [rip + 6f]",
    "xor esi, esi",
    "call 4f",
    "xor r12d, r12d",
    "1: inc r12d",
    "mov ecx, r12d",
    "and ecx, 3",
    "mov eax, 1",
    "shl eax, cl",
    "mov [rsp], rax",
    "mov eax, 203", // sched_setaffinity
    "xor edi, edi",
    "mov esi, 8",
    "mov rdx, rsp",
    "syscall",      // fails if there is no such CPU
    "xor eax, eax", // read
    "xor edi, edi",
    "mov rsi, rsp",
    "mov edx, 4096",
    "call 4f",
    "mov ebx, eax",
    "mov rsi, rsp",
    "2: mov eax, 1", // write
    "mov edi, 1",
    "mov edx, ebx",
    "call 4f",
    "add rsi, rax",
    "sub ebx, eax",
    "jnz 2b",
    "jmp 1b",
    // Makes a system call and ends the program if it fails.
    "4: syscall",
    "test rax, rax",
    "js 9f",
    "ret",
    "9: neg eax",
    "mov edi, eax",
    "mov eax, 60", // exit
    "syscall",
    "7: .ascii \"TiVisor: ready.\\n\"",
    ".balign 8",
    "6: .quad 1, 0",
    // No flags for input and output, 115200 baud with 8 bits, the receiver on, no modem control,
    // and no local flags. Reads wait for one byte (VMIN, the seventh of the control characters).
    "8: .long 0, 0, 0x18b2, 0",
    ".byte 0",
    ".byte 0, 0, 0, 0, 0, 0, 1, 0, 0, 0",
    ".byte 0, 0, 0, 0, 0, 0, 0, 0, 0",
);

// Enables the FIFOs and sends one byte. Then it sends back each byte, but is slower than the host,
// so the FIFO is full most of the time.
machine_code!(
    slow_echo,
    "mov edx, 0x3fa",
    "mov al, 1",
    "out dx, al",
    "mov edx, 0x3f8",
    "out dx, al",
    "1: mov edx, 0x3fd",
    "in al, dx",
    "test al, 1",
    "jz 1b",
    "mov edx, 0x3f8",
    "in al, dx",
    "out dx, al",
    "mov ecx, 10000",
    "2: pause",
    "dec ecx",
    "jnz 2b",
    "jmp 1b",
);

// Takes all bytes in the handler for COM1 and sends them back. The handler looks at the IIR only once,
// and then reads as many bytes as the trigger level, or one after a timeout. The command line is the
// value of the trigger level in the FCR.
machine_code!(
    one_look_echo,
    "mov esi, [rsi + 0x228]", // the address of the command line
    "movzx ebx, byte ptr [rsi]",
    "and ebx, 3",
    "lea rax, [rip + 7f]",
    "movzx ebp, byte ptr [rax + rbx]",
    "mov esp, 0x1fff000",
    // The IDT has only vector 0x40.
    "mov edi, 0x1ffc400",
    "lea rax, [rip + 4f]",
    "mov [rdi], ax",
    "mov word ptr [rdi + 2], cs",
    "mov word ptr [rdi + 4], 0x8e00",
    "shr rax, 16",
    "mov [rdi + 6], ax",
    "mov qword ptr [rdi + 8], 0",
    "push 0x1ffc000",
    "push 0",
    "mov word ptr [rsp + 6], 0xfff",
    "lidt [rsp + 6]",
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400", // x2APIC mode
    "wrmsr",
    "mov ecx, 0x80f",
    "xor edx, edx",
    "mov eax, 0x1ff",
    "wrmsr",
    "mov edi, 0xfec00000", // edges of input 4 of the IOAPIC are vector 0x40 of APIC ID 0
    "mov dword ptr [rdi], 0x19",
    "mov dword ptr [rdi + 0x10], 0",
    "mov dword ptr [rdi], 0x18",
    "mov dword ptr [rdi + 0x10], 0x40",
    "mov edx, 0x3fa",
    "mov eax, ebx",
    "shl eax, 6",
    "or eax, 1",
    "out dx, al",
    "mov edx, 0x3fc",
    "mov al, 8",
    "out dx, al",
    "mov edx, 0x3f9",
    "mov al, 1",
    "out dx, al",
    "mov edx, 0x3f8",
    "out dx, al",
    "sti",
    "1: hlt",
    "jmp 1b",
    "4: mov edx, 0x3fa",
    "in al, dx",
    "and eax, 0xf",
    "mov edx, 0x3f8",
    "mov ecx, ebp",
    "cmp eax, 0x4",
    "je 5f",
    "mov ecx, 1",
    "cmp eax, 0xc",
    "jne 6f",
    "5: in al, dx",
    "out dx, al",
    "dec ecx",
    "jnz 5b",
    "6: mov ecx, 0x80b", // EOI
    "xor eax, eax",
    "xor edx, edx",
    "wrmsr",
    "iretq",
    "7: .byte 1, 4, 8, 14",
);

fn linux() -> BootSource {
    BootSource::Kernel(Kernel {
        image: boot::kernel(),
        initramfs: boot::cpio("init", &boot::elf(echo_init())),
        // Messages of the kernel would be in the middle of what comes back.
        command_line: b"console=ttyS0 panic=-1 quiet loglevel=1".to_vec(),
    })
}

fn small_guest() -> BootSource {
    BootSource::Kernel(Kernel::new(boot::bzimage(slow_echo())))
}

/// Bytes with all values in an order that shows each mistake.
fn test_data(len: usize) -> Vec<u8> {
    let mut state = 1_u32;
    let next = || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        (state >> 8) as u8
    };
    std::iter::repeat_with(next).take(len).collect()
}

/// Sends everything, also while the VM is replaced.
fn send(input: &SerialInput, mut data: &[u8]) {
    while !data.is_empty() {
        assert!(input.wait(TIMEOUT), "nothing was accepted");
        data = &data[input.send(data)..];
    }
}

/// Sends to a paused VM until it takes nothing more, and returns how much it took.
fn fill(input: &SerialInput, data: &[u8]) -> usize {
    let mut taken = 0;
    // Much longer than the line is busy.
    while input.wait(Duration::from_millis(50)) {
        taken += input.send(&data[taken..]);
    }
    taken
}

fn len(output: &Output) -> usize {
    output.0.lock().unwrap().len()
}

/// Waits until the guest has sent this much. The time begins again whenever it sends something.
fn wait_for_len(output: &Output, expected: usize) {
    let mut last = (len(output), Instant::now());
    while last.0 < expected {
        thread::sleep(Duration::from_millis(1));
        let now = len(output);
        if now != last.0 {
            last = (now, Instant::now());
        }
        assert!(last.1.elapsed() < TIMEOUT, "{now} of {expected} bytes");
    }
}

/// Fails if there is more or less than this after the first `start` bytes.
fn assert_received(output: &Output, start: usize, data: &[u8]) {
    wait_for_len(output, start + data.len());
    // For bytes that come twice.
    thread::sleep(Duration::from_millis(50));
    let output = output.0.lock().unwrap();
    let received = &output[start..];
    if received != data {
        let same = received.iter().zip(data).take_while(|(a, b)| a == b);
        let (len, same) = (received.len(), same.count());
        panic!("{len} of {} bytes, wrong from {same} on", data.len());
    }
}

/// The ends of the line, which stay the same when the VM is replaced.
#[derive(Clone, Default)]
struct Ends {
    input: SerialInput,
    output: Output,
}

struct Guest {
    machine: thread::JoinHandle<()>,
    handle: MachineHandle,
    ends: Ends,
}

impl Guest {
    fn new(vcpus: u32, ram: u64, boot: BootSource) -> Self {
        let ends = Ends::default();
        let topology = Topology::one_package(vcpus);
        let mut config = Config::new(topology, ram, boot, Duration::ZERO);
        config.serial = Box::new(ends.output.clone());
        config.serial_input = ends.input.clone();
        Self::start(Machine::new(Host::open().unwrap(), config).unwrap(), ends)
    }

    fn start(mut machine: Machine, ends: Ends) -> Self {
        Self {
            handle: machine.handle(),
            machine: thread::spawn(move || assert_eq!(machine.run().unwrap(), End::Requested)),
            ends,
        }
    }

    /// Returns the length of the output when Linux was ready.
    fn linux(vcpus: u32) -> (Self, usize) {
        let guest = Self::new(vcpus, RAM, linux());
        let start = Instant::now();
        loop {
            let output = guest.ends.output.0.lock().unwrap().clone();
            if output.ends_with(READY) {
                return (guest, output.len());
            }
            let text = String::from_utf8_lossy(&output);
            // The kernel prints nothing until then.
            assert!(start.elapsed() < 3 * TIMEOUT, "not ready:\n{text}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn end(self) {
        assert!(self.handle.end());
        wait::join(self.machine, TIMEOUT);
    }

    /// Saves the VM and ends it.
    fn save(self, files: &Files) -> SavedState {
        let borrowed = SaveFiles {
            state: &files.state,
            ram: &files.ram,
        };
        self.handle.save(&borrowed, TIMEOUT, &|| false).unwrap();
        self.end();
        let mut data = vec![0; files.state.metadata().unwrap().len() as usize];
        files.state.read_exact_at(&mut data, 0).unwrap();
        SavedState::read_from(&data[..]).unwrap()
    }
}

/// Continues the VM in the background.
fn restore(host: Host, state: SavedState, files: &Files, boot: BootSource, old: &Ends) -> Guest {
    let configuration = &state.contents.configuration;
    let (topology, ram) = (configuration.topology, configuration.ram());
    let mut config = Config::new(topology, ram, boot, Duration::ZERO);
    config.serial = Box::new(old.output.clone());
    config.serial_input = old.input.clone();
    let saved = SavedVm {
        state,
        ram: &files.ram,
        generation_id: OnRestore::New,
        waits: true,
        time: GuestTime::Saved,
    };
    let machine = Machine::restore(host, config, saved, &|| false).unwrap();
    let guest = Guest::start(machine, old.clone());
    let start = Instant::now();
    while guest.handle.state() != VmState::Prepared {
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(old.input.send(b"x"), 0, "the VM does not run yet");
    guest.handle.resume(TIMEOUT).unwrap();
    guest
}

/// Gives this thread, and those that it creates, the restrictions of `tivisor run`.
fn restricted_host() -> Host {
    let uses = Uses {
        restore: true,
        ..Uses::default()
    };
    let isolation = Isolation::begin(&uses).unwrap();
    let mut host = Host::open().unwrap();
    isolation.restrict(&mut host).unwrap();
    let error = File::open("/dev/null").unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EACCES));
    host
}

fn linux_receives(vcpus: u32, len: usize) {
    // Linux loses bytes if the program is too far behind, which a busy host can cause.
    const MAX_UNREAD: usize = 32 << 10;
    let (guest, start) = Guest::linux(vcpus);
    let data = test_data(len);
    let mut sent = 0;
    for part in data.chunks(4096) {
        wait_for_len(
            &guest.ends.output,
            (start + sent).saturating_sub(MAX_UNREAD),
        );
        send(&guest.ends.input, part);
        sent += part.len();
    }
    assert_received(&guest.ends.output, start, &data);
    guest.end();
}

#[test]
fn linux_receives_everything_in_order() {
    linux_receives(1, 40_000);
}

#[test]
fn linux_receives_everything_in_order_with_4_vcpus() {
    linux_receives(4, 40_000);
}

/// Without another edge for the rest of the bytes, the FIFO would stay full.
#[test]
fn a_driver_that_looks_at_the_cause_only_once_receives_everything() {
    for trigger in 0..4 {
        let boot = BootSource::Kernel(Kernel {
            command_line: vec![b'0' + trigger],
            ..Kernel::new(boot::bzimage(one_look_echo()))
        });
        let guest = Guest::new(1, 32 << 20, boot);
        wait_for_len(&guest.ends.output, 1);
        let data = test_data(2000);
        send(&guest.ends.input, &data);
        assert_received(&guest.ends.output, 1, &data);
        guest.end();
    }
}

/// Saves while the host sends, after about `before` bytes came back.
fn linux_receives_over_a_save(before: usize, len: usize) {
    let (guest, start) = Guest::linux(4);
    let data = test_data(len);
    let ends = guest.ends.clone();
    let Ends { input, output } = &ends;
    thread::scope(|scope| {
        let (saved, wait) = mpsc::channel();
        let data = &data;
        scope.spawn(move || {
            let (first, last) = data.split_at(data.len() - 2000);
            send(input, first);
            wait.recv().unwrap();
            send(input, last);
        });
        wait_for_len(output, start + before);
        let files = Files::in_memory();
        let state = guest.save(&files);
        saved.send(()).unwrap();
        let host = Host::open().unwrap();
        let guest = restore(host, state, &files, linux(), &ends);
        assert_received(output, start, data);
        guest.end();
    });
}

#[test]
fn linux_receives_everything_over_a_save() {
    linux_receives_over_a_save(5000, 40_000);
}

/// The place of the files for [`small_guest_in_another_process`].
const DIRECTORY: &str = "TIVISOR_TEST_SERIAL_DIRECTORY";
/// What the small guest gets before the save, and in the other process.
const BEFORE: usize = 100;
const ALL: usize = 400;

/// The FIFO is full when the VM is saved. The other process has the restrictions of `tivisor run`,
/// also for the thread that sends.
#[test]
fn a_guest_in_another_process_reads_what_it_had_not_read_and_what_comes_later() {
    let guest = Guest::new(1, 32 << 20, small_guest());
    let Ends { input, output } = &guest.ends.clone();
    let data = test_data(ALL);
    let (first, rest) = data.split_at(BEFORE);
    // Before that, the guest clears the receiver.
    wait_for_len(output, 1);
    send(input, first);
    assert_received(output, 1, first);
    guest.handle.pause(TIMEOUT).unwrap();
    assert_eq!(fill(input, rest), 16);
    let files = Files::on_disk();
    let state = guest.save(&files);
    assert_eq!(state.contents.serial.received, rest[..16]);

    let mut command = Command::new(std::env::current_exe().unwrap());
    let name = "small_guest_in_another_process";
    command.args(["--exact", name, "--ignored", "--nocapture"]);
    command.env(DIRECTORY, files.directory.as_ref().unwrap());
    let output = command.output().unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let (out, err) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "{}\n{out}\n{err}", output.status);
    assert!(out.contains("all was received"), "{out}\n{err}");
}

#[test]
#[ignore = "only for another test"]
fn small_guest_in_another_process() {
    let Some(directory) = std::env::var_os(DIRECTORY) else {
        return;
    };
    let open = |name| File::open(Path::new(&directory).join(name)).unwrap();
    let files = Files {
        state: open("state"),
        ram: open("ram"),
        directory: None,
    };
    let restored = move || {
        let host = restricted_host();
        let state = SavedState::read_from_file(&files.state).unwrap();
        let ends = Ends::default();
        let guest = restore(host, state, &files, small_guest(), &ends);
        let Ends { input, output } = &ends;
        let data = test_data(ALL);
        let rest = &data[BEFORE..];
        send(input, &rest[16..]);
        assert_received(output, 0, rest);
        // The guest starts again and sends its first byte.
        assert_eq!(guest.handle.reset(), Ok(1));
        let start = rest.len() + 1;
        wait_for_len(output, start);
        send(input, b"abc");
        assert_received(output, start, b"abc");
        guest.end();
    };
    // The test has threads already, but this one creates its own.
    wait::join(thread::spawn(restored), 4 * TIMEOUT);
    println!("all was received");
}

#[test]
fn the_input_continues_after_a_reset() {
    let guest = Guest::new(1, 32 << 20, small_guest());
    let mut start = 1;
    for round in 1..=4 {
        // The guest clears the receiver when it starts, so what comes earlier can be lost.
        wait_for_len(&guest.ends.output, start);
        send(&guest.ends.input, b"abc");
        assert_received(&guest.ends.output, start, b"abc");
        start += 4;
        if round < 4 {
            assert_eq!(guest.handle.reset(), Ok(round));
        }
    }
    guest.end();
}

/// Runs `action` while another thread waits for the input, and returns the result of the wait.
fn wait_during(input: &SerialInput, timeout: Duration, action: impl FnOnce()) -> bool {
    assert!(!input.wait(Duration::ZERO));
    thread::scope(|scope| {
        let waiter = scope.spawn(|| (input.wait(timeout), Instant::now()));
        // Usually long enough for the other thread to wait. If not, the result is the same.
        thread::sleep(Duration::from_millis(20));
        let start = Instant::now();
        action();
        let (accepts, end) = waiter.join().unwrap();
        assert!(!accepts || end.saturating_duration_since(start) < TIMEOUT / 2);
        accepts
    })
}

/// The VM stays paused after a save that fails, but the input continues at once.
#[test]
fn the_input_continues_after_a_save_that_fails() {
    let guest = Guest::new(1, 32 << 20, small_guest());
    let Guest { handle, ends, .. } = &guest;
    let input = &ends.input;
    wait_for_len(&guest.ends.output, 1);
    handle.pause(TIMEOUT).unwrap();
    let save = |files: &Files, is_canceled: &dyn Fn() -> bool| {
        let files = SaveFiles {
            state: &files.state,
            ram: &files.ram,
        };
        // Otherwise, a busy line would look like a stopped one.
        assert!(input.wait(TIMEOUT));
        let was_stopped = Cell::new(false);
        thread::scope(|scope| {
            let result = handle.save(&files, TIMEOUT, &|| {
                if !was_stopped.get() && !input.wait(Duration::ZERO) {
                    was_stopped.set(true);
                    scope.spawn(|| assert!(input.wait(TIMEOUT)));
                    // Usually long enough for the other thread to wait.
                    thread::sleep(Duration::from_millis(20));
                }
                was_stopped.get() && is_canceled()
            });
            assert!(was_stopped.get(), "the input was not stopped");
            if result.is_ok() {
                assert!(!input.wait(Duration::from_millis(20)), "it is saved");
                assert_eq!(input.send(b"x"), 0);
                // It stays so, because somebody can have continued with the saved data.
                let mut full = Files::in_memory();
                full.ram = full_file();
                let borrowed = SaveFiles {
                    state: &full.state,
                    ram: &full.ram,
                };
                let again = handle.save(&borrowed, TIMEOUT, &|| false);
                assert!(matches!(again, Err(SaveError::Ram(_))), "{again:?}");
                assert!(!input.wait(Duration::from_millis(20)), "it is still saved");
                handle.resume(TIMEOUT).unwrap();
            }
            result
        })
    };

    let result = save(&Files::in_memory(), &|| true);
    assert!(matches!(result, Err(SaveError::Canceled)), "{result:?}");
    assert_eq!(input.send(b"a"), 1);

    let mut files = Files::in_memory();
    files.ram = full_file();
    let result = save(&files, &|| false);
    assert!(matches!(result, Err(SaveError::Ram(_))), "{result:?}");
    assert!(input.wait(TIMEOUT));
    assert_eq!(input.send(b"b"), 1);
    assert_eq!(len(&guest.ends.output), 1, "the VM is paused");

    // After a success, it continues with the VM.
    save(&Files::in_memory(), &|| false).unwrap();
    send(input, b"c");
    assert_received(&guest.ends.output, 1, b"abc");
    guest.end();
}

/// A file that cannot grow.
fn full_file() -> File {
    // SAFETY: the name is a valid string, and the result is a new descriptor.
    unsafe {
        let fd = libc::memfd_create(
            c"full".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        );
        assert!(fd >= 0);
        assert_eq!(libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_GROW), 0);
        File::from_raw_fd(fd)
    }
}

#[test]
fn nobody_waits_for_a_vm_that_was_replaced_or_has_ended() {
    let guest = Guest::new(1, 32 << 20, small_guest());
    let input = guest.ends.input.clone();
    wait_for_len(&guest.ends.output, 1);
    guest.handle.pause(TIMEOUT).unwrap();
    fill(&input, &[0; 32]);
    let reset = || assert_eq!(guest.handle.reset(), Ok(1));
    assert!(wait_during(&input, TIMEOUT, reset), "the next VM has room");
    fill(&input, &[0; 32]);
    // Nothing follows, so only the timeout ends this.
    let timeout = Duration::from_millis(500);
    let start = Instant::now();
    assert!(!wait_during(&input, timeout, || guest.end()));
    assert!(start.elapsed() < TIMEOUT);
    assert_eq!(input.send(b"a"), 0);
}

#[test]
#[ignore = "takes minutes"]
fn linux_receives_everything_long() {
    for vcpus in [1, 4] {
        linux_receives(vcpus, 1_000_000);
    }
    for round in 0..50 {
        linux_receives_over_a_save(100 + 317 * round, 30_000);
    }
}
