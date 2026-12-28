//! A Linux guest that exchanges data with the other side of its network interface over TCP.
//!
//! The side that connects first sends [`LEN`] bytes and their checksum, and then gets as many.
//! The guest does that twice after each boot, with a new start of the driver in between. Then
//! it restarts the VM.
//!
//! It does not matter on which vCPU the program removes the driver, unlike in `tests/virtio.rs`.
//! Interrupts that the device has sent before could still be on their way, and here both vCPUs get
//! some. But the connection has ended by then, and it happens only once after each boot.

#![allow(dead_code, reason = "no test file uses everything")]

use std::io::{self, Read, Write};
use std::sync::mpsc::{Receiver, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use tivisor::control::{Event, ResetReason};
use tivisor::host::Host;
use tivisor::linux::Kernel;
use tivisor::machine::{AddDevices, BootSource, Config, End, Machine, MachineError, MachineHandle};
use tivisor::save::SaveFiles;
use tivisor::topology::Topology;

use super::boot::{
    cpio, elf, has_no_problems, has_no_problems_with_firmware, kernel, program_output,
};
use super::remote::{Output, TIMEOUT};
use super::{linux_events, wait};

/// Bytes in each direction.
pub const LEN: usize = 32 << 20;

/// What the guest prints each time it has got the right data.
pub const WORKS: &str = "TiVisor: TCP works.";

/// The arguments for the program, at the end of the command line. The guest waits for a
/// connection to 10.0.0.1, or connects to that address from 10.0.0.2. The number of its virtio
/// device follows, among all of the VM.
pub const SERVER: &str = "-- s0";
pub const CLIENT: &str = "-- c0";
/// For a VM that also has a device for random numbers.
pub const SECOND_CLIENT: &str = "-- c1";

/// The command line of the kernel.
pub fn command_line(role: &str) -> String {
    format!("console=ttyS0 panic=-1 {role}")
}

/// The only file in it is the program.
pub fn initramfs() -> Vec<u8> {
    cpio("init", &elf(net_init()))
}

/// The next byte of a checksum.
fn add(sum: u64, byte: u8) -> u64 {
    sum.rotate_left(5).wrapping_add(byte.into())
}

/// The other side of a guest that connects.
pub fn exchange(mut connection: impl Read + Write) -> io::Result<()> {
    let mut data = vec![0; LEN + 8];
    connection.read_exact(&mut data)?;
    let (data, expected) = data.split_at_mut(LEN);
    let is_same = |sum: u64, bytes: &[u8]| sum.to_le_bytes() == bytes;
    let sum = data.iter().fold(0, |sum, &byte| add(sum, byte));
    assert!(is_same(sum, expected), "the data of the guest is wrong");
    for (position, byte) in data.iter_mut().enumerate() {
        *byte = (position >> 7) as u8 ^ position as u8;
    }
    let sum = data.iter().fold(0, |sum, &byte| add(sum, byte));
    connection.write_all(data)?;
    connection.write_all(&sum.to_le_bytes())?;
    // The guest ends the connection.
    connection.read(&mut [0]).map(|_| ())
}

/// The machine with the guest.
pub struct Guest {
    pub output: Output,
    handle: MachineHandle,
    events: Receiver<Event>,
    machine: JoinHandle<Result<End, MachineError>>,
    /// Fails if the kernel complains.
    check: fn(&str),
}

/// The machine before it exists. Everything after this needs no more files.
pub struct Prepared {
    config: Config,
    output: Output,
    events: Receiver<Event>,
    check: fn(&str),
}

impl Prepared {
    /// `role` is [`SERVER`] or [`CLIENT`], and `add_devices` adds the network interface.
    pub fn new(role: &str, add_devices: AddDevices) -> Self {
        let boot = BootSource::Kernel(Kernel {
            image: kernel(),
            initramfs: initramfs(),
            command_line: command_line(role).into_bytes(),
        });
        Self::with_boot(boot, add_devices)
    }

    /// The same for a guest that gets its role in another way, for example from a disk.
    pub fn with_boot(boot: BootSource, add_devices: AddDevices) -> Self {
        let check = match boot {
            BootSource::Kernel(_) => has_no_problems,
            _ => has_no_problems_with_firmware,
        };
        let output = Output::default();
        let (sender, events) = channel();
        let topology = Topology::one_package(2);
        let mut config = Config::new(topology, 256 << 20, boot, Duration::ZERO);
        config.serial = Box::new(output.clone());
        config.add_devices = add_devices;
        config.on_event = Box::new(move |_, event| {
            use Event::{HugePagesMissing, HugePagesUnknown, NewGenerationId, Restored, Started};
            // Whether 2 MiB pages are missing depends on the host. It is unknown if another VM
            // of the same process has already protected the memory of the process.
            if !matches!(
                event,
                Started { .. }
                    | Restored(_)
                    | NewGenerationId(_)
                    | HugePagesMissing(_)
                    | HugePagesUnknown(_)
            ) {
                sender.send(event).unwrap();
            }
        });
        Self {
            config,
            output,
            events,
            check,
        }
    }

    /// Runs what `create` makes of it, which can also be a machine that was saved.
    pub fn run(self, create: impl FnOnce(Config) -> Machine) -> Guest {
        let mut machine = create(self.config);
        let handle = machine.handle();
        let run = move || {
            let result = machine.run();
            // Then nobody uses the network interface either.
            machine.wait_until_unused(TIMEOUT).unwrap();
            result
        };
        Guest {
            output: self.output,
            handle,
            events: self.events,
            machine: std::thread::spawn(run),
            check: self.check,
        }
    }
}

impl Guest {
    /// A new machine. The arguments are those of [`Prepared::new`].
    pub fn start(role: &str, add_devices: AddDevices) -> Self {
        let create = |config| Machine::new(Host::open().unwrap(), config).unwrap();
        Prepared::new(role, add_devices).run(create)
    }

    /// Whether the machine has not ended by itself.
    pub fn is_running(&self) -> bool {
        !self.machine.is_finished()
    }

    /// Saves the machine, which ends with that.
    #[track_caller]
    pub fn save(self, files: &SaveFiles<'_>) {
        let result = self.handle.save(files, TIMEOUT, &|| false);
        result.unwrap_or_else(|e| panic!("{e}:\n{}", self.text()));
        let text = self.text();
        assert!(self.handle.end());
        assert_eq!(wait::join(self.machine, TIMEOUT).unwrap(), End::Requested);
        (self.check)(&text);
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.output.0.lock().unwrap()).into_owned()
    }

    /// Waits until the guest restarts the VM, which it does only after it has got everything.
    #[track_caller]
    pub fn wait_for_restart(&self) {
        let event = linux_events::next(&self.events, &self.output);
        assert_eq!(
            event,
            Ok(Event::Reset(ResetReason::Guest)),
            "{}",
            self.text()
        );
    }

    /// Ends the VM after this many restarts.
    #[track_caller]
    pub fn end(self, restarts: usize) {
        self.handle.end();
        let text = self.text();
        assert_eq!(wait::join(self.machine, TIMEOUT).unwrap(), End::Requested);
        // The guest had no slow operations that exceed the limit.
        let delays = self.handle.delay_statistics();
        assert_eq!(delays.count, 0, "{delays:?}");
        (self.check)(&text);
        let works = program_output(&text).matches(WORKS).count();
        assert!(works >= 2 * restarts, "{text}");
    }
}

// Constant registers: rbp is the argument, r15 a buffer of 1 MiB, r14 the rounds that are left.
// r13 is the connection. The stack begins with 64 bytes for structures.
machine_code!(
    net_init,
    "mov rax, [rsp + 16]", // the first argument
    "movzx ebp, word ptr [rax]",
    "sub rsp, 0x100000",
    "mov r15, rsp",
    "sub rsp, 64",
    "mov eax, 83", // mkdir
    "lea rdi, [rip + 30f]",
    "xor esi, esi",
    "call 4f",
    "mov eax, 165", // mount
    "lea rdi, [rip + 31f]",
    "lea rsi, [rip + 30f]",
    "mov rdx, rdi",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "call 4f",
    "mov r14d, 2",
    // Sets the address of eth0 and starts it.
    "10: mov eax, 41", // socket
    "mov edi, 2",
    "mov esi, 2",
    "xor edx, edx",
    "call 4f",
    "mov r12d, eax",
    "mov rax, 0x30687465", // eth0
    "mov [rsp], rax",
    "mov qword ptr [rsp + 8], 0",
    "mov dword ptr [rsp + 16], 2", // AF_INET
    "mov eax, 0x0100000a",
    "cmp bpl, 0x73", // s
    "je 11f",
    "mov eax, 0x0200000a",
    "11: mov [rsp + 20], eax",
    "mov qword ptr [rsp + 24], 0",
    "mov esi, 0x8916", // SIOCSIFADDR
    "call 5f",
    "mov dword ptr [rsp + 16], 1", // IFF_UP
    "mov esi, 0x8914",             // SIOCSIFFLAGS
    "call 5f",
    "mov edi, r12d",
    "call 6f",
    // 10.0.0.1, port 5000.
    "mov dword ptr [rsp], 0x88130002",
    "mov dword ptr [rsp + 4], 0x0100000a",
    "mov qword ptr [rsp + 8], 0",
    "cmp bpl, 0x73",
    "je 13f",
    // Tries to connect until the other side is ready.
    "12: call 7f",
    "mov r13d, eax",
    "mov edi, eax",
    "mov eax, 42", // connect
    "mov rsi, rsp",
    "mov edx, 16",
    "syscall",
    "test rax, rax",
    "jns 14f",
    "mov edi, r13d",
    "call 6f",
    "mov eax, 35", // nanosleep
    "lea rdi, [rip + 36f]",
    "xor esi, esi",
    "call 4f",
    "jmp 12b",
    "14: call 20f",
    "call 22f",
    "mov edi, r13d",
    "call 6f",
    "jmp 16f",
    // Waits for a connection.
    "13: call 7f",
    "mov r12d, eax",
    "mov dword ptr [rsp + 16], 1",
    "mov edi, eax",
    "mov eax, 54", // setsockopt
    "mov esi, 1",
    "mov edx, 2", // SO_REUSEADDR
    "lea r10, [rsp + 16]",
    "mov r8d, 4",
    "call 4f",
    "mov eax, 49", // bind
    "mov edi, r12d",
    "mov rsi, rsp",
    "mov edx, 16",
    "call 4f",
    "mov eax, 50", // listen
    "mov edi, r12d",
    "mov esi, 1",
    "call 4f",
    "mov eax, 43", // accept
    "mov edi, r12d",
    "xor esi, esi",
    "xor edx, edx",
    "call 4f",
    "mov r13d, eax",
    "mov edi, r12d",
    "call 6f",
    "call 22f",
    "call 20f",
    // The other side ends the connection when it has got everything. If that is lost, because
    // the other side starts again, 5 seconds have to be enough.
    "mov qword ptr [rsp + 16], 5",
    "mov qword ptr [rsp + 24], 0",
    "mov eax, 54",
    "mov edi, r13d",
    "mov esi, 1",
    "mov edx, 20", // SO_RCVTIMEO
    "lea r10, [rsp + 16]",
    "mov r8d, 16",
    "call 4f",
    "xor eax, eax", // read
    "mov edi, r13d",
    "mov rsi, r15",
    "mov edx, 1",
    "syscall",
    "mov edi, r13d",
    "call 6f",
    // The driver starts again, or the VM.
    "16: lea rsi, [rip + 34f]",
    "mov edx, 20",
    "call 2f",
    "dec r14d",
    "jz 17f",
    "lea rdi, [rip + 32f]",
    "call 8f",
    "lea rdi, [rip + 33f]",
    "call 8f",
    "jmp 10b",
    "17: mov eax, 16", // ioctl
    "mov edi, 1",
    "mov esi, 0x5409", // TCSBRK, with an argument that means tcdrain
    "mov edx, 1",
    "call 4f",
    "mov eax, 169", // reboot
    "mov edi, 0xfee1dead",
    "mov esi, 672274793",
    "mov edx, 0x1234567", // LINUX_REBOOT_CMD_RESTART
    "call 4f",
    "ud2",
    // Writes `edx` bytes at `rsi` to the console.
    "2: mov eax, 1",
    "mov edi, 1",
    // Makes a system call and ends the program if it fails.
    "4: syscall",
    "test rax, rax",
    "js 9f",
    "ret",
    "9: neg eax",
    "mov edi, eax",
    "mov eax, 60", // exit
    "syscall",
    // The operation `esi` on eth0.
    "5: mov eax, 16",
    "mov edi, r12d",
    "lea rdx, [rsp + 8]",
    "jmp 4b",
    // Closes `edi`.
    "6: mov eax, 3",
    "jmp 4b",
    // Creates a socket for TCP.
    "7: mov eax, 41",
    "mov edi, 2",
    "mov esi, 1",
    "xor edx, edx",
    "jmp 4b",
    // Writes the name of the device to the file `rdi`.
    "8: mov eax, 2", // open
    "mov esi, 1",
    "call 4b",
    "mov r12d, eax",
    "mov edi, eax",
    "mov eax, 1",
    "mov rcx, 0x6f6974726976", // virtio
    "movzx esi, bp",
    "shr esi, 8",
    "shl rsi, 48",
    "or rcx, rsi",
    "mov [rsp + 8], rcx",
    "lea rsi, [rsp + 8]",
    "mov edx, 7",
    "call 4b",
    "mov edi, r12d",
    "jmp 6b",
    // Sends the data. The byte at each position is the sum of two bytes of the position.
    "20: xor ebx, ebx", // the checksum
    "xor r9d, r9d",     // the position
    "21: mov r8, r15",
    "24: mov eax, r9d",
    "shr eax, 12",
    "add eax, r9d",
    "mov [r8], al",
    "movzx eax, al",
    "rol rbx, 5",
    "add rbx, rax",
    "inc r8",
    "inc r9d",
    "test r9d, 0xfffff",
    "jnz 24b",
    "mov r10d, 0x100000",
    "mov rsi, r15",
    "call 25f",
    "cmp r9d, 0x2000000",
    "jne 21b",
    "mov [r15], rbx",
    "mov rsi, r15",
    "mov r10d, 8",
    // Writes `r10d` bytes at `rsi` to the connection.
    "25: mov eax, 1",
    "mov edi, r13d",
    "mov edx, r10d",
    "call 4b",
    "add rsi, rax",
    "sub r10d, eax",
    "jnz 25b",
    "ret",
    // Receives the data and compares the checksum.
    "22: xor ebx, ebx",
    "mov r9d, 0x2000000",
    "26: mov edx, 0x100000",
    "cmp r9d, edx",
    "cmovb edx, r9d",
    "call 28f",
    "sub r9d, eax",
    "mov r8, r15",
    "27: movzx ecx, byte ptr [r8]",
    "rol rbx, 5",
    "add rbx, rcx",
    "inc r8",
    "dec eax",
    "jnz 27b",
    "test r9d, r9d",
    "jnz 26b",
    "mov edx, 8",
    "call 28f",
    "cmp [r15], rbx",
    "jne 29f",
    "ret",
    // Reads up to `edx` bytes from the connection. It must not end here.
    "28: xor eax, eax",
    "mov edi, r13d",
    "mov rsi, r15",
    "call 4b",
    "test eax, eax",
    "jz 29f",
    "ret",
    // Shows an exit code that is no error number.
    "29: mov eax, -200",
    "jmp 9b",
    "30: .asciz \"/sys\"",
    "31: .asciz \"sysfs\"",
    "32: .asciz \"/sys/bus/virtio/drivers/virtio_net/unbind\"",
    "33: .asciz \"/sys/bus/virtio/drivers/virtio_net/bind\"",
    "34: .ascii \"TiVisor: TCP works.\\n\"",
    ".balign 8",
    "36: .quad 0, 10000000",
);
