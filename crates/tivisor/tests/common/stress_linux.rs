//! Linux with a process on each of 4 CPUs. Together, they compare all clocks all the time. They also
//! read random numbers from a device, sleep, and tell how often the power button was pressed.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tivisor::bus::{ConfigChange, Device};
use tivisor::linux::Kernel;
use tivisor::machine::{BootSource, Config};

use super::boot;
use super::busy_linux::{self, VCPUS, add_rng};
use super::remote::Output;

const PORTS: u16 = 0x700;
const CPUS: usize = VCPUS as usize;

// R13 is a page that the processes share: a lock, and the last values of the clocks from offset 16.
// RBX is the number of the CPU, and RBP the function of the vDSO.
machine_code!(
    stress_init,
    // The vDSO is in the auxiliary vector, after the arguments and the environment.
    "mov rcx, [rsp]",
    "lea rsi, [rsp + rcx * 8 + 16]",
    "1: lodsq",
    "test rax, rax",
    "jnz 1b",
    "2: lodsq",
    "mov rdx, rax",
    "lodsq",
    "test rdx, rdx",
    "jz 9f",
    "cmp rdx, 33", // AT_SYSINFO_EHDR
    "jne 2b",
    "mov rbx, rax",
    // Its dynamic section has the symbols (r8) and their names (r9).
    "mov rsi, [rbx + 32]",
    "add rsi, rbx",
    "3: cmp dword ptr [rsi], 2", // PT_DYNAMIC
    "je 4f",
    "add rsi, 56",
    "jmp 3b",
    "4: mov rsi, [rsi + 16]",
    "add rsi, rbx",
    "5: lodsq",
    "mov rdx, rax",
    "lodsq",
    "add rax, rbx",
    "cmp rdx, 6", // DT_SYMTAB
    "cmove r8, rax",
    "cmp rdx, 5", // DT_STRTAB
    "cmove r9, rax",
    "test rdx, rdx",
    "jnz 5b",
    "6: add r8, 24",
    "mov edi, [r8]",
    "add rdi, r9",
    "lea rsi, [rip + 60f]",
    "mov ecx, 21",
    "repe cmpsb",
    "jne 6b",
    "mov rbp, [r8 + 8]",
    "add rbp, rbx",
    "sub rsp, 1024",
    "and rsp, -16",
    "mov eax, 172", // iopl, also for the children
    "mov edi, 3",
    "call 8f",
    "mov eax, 83", // mkdir
    "lea rdi, [rip + 61f]",
    "xor esi, esi",
    "syscall", // may exist
    "mov eax, 83",
    "lea rdi, [rip + 63f]",
    "xor esi, esi",
    "syscall",
    "mov eax, 165", // mount
    "lea rdi, [rip + 62f]",
    "lea rsi, [rip + 61f]",
    "mov rdx, rdi",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "call 8f",
    "mov eax, 165",
    "lea rdi, [rip + 64f]",
    "lea rsi, [rip + 63f]",
    "mov rdx, rdi",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "call 8f",
    "lea rdi, [rip + 65f]",
    "call 7f",
    "mov edi, eax",
    "mov eax, 313", // finit_module
    "lea rsi, [rip + 66f]",
    "mov edx, 4", // MODULE_INIT_COMPRESSED_FILE
    "call 8f",
    "lea rdi, [rip + 67f]",
    "call 7f",
    "mov r12d, eax",
    "lea rdi, [rip + 68f]",
    "call 7f",
    "mov r14d, eax",
    "lea rdi, [rip + 69f]",
    "call 7f",
    "mov r15d, eax",
    "mov eax, 9", // mmap
    "xor edi, edi",
    "mov esi, 4096",
    "mov edx, 3",
    "mov r10d, 0x21", // MAP_SHARED | MAP_ANONYMOUS
    "mov r8, -1",
    "xor r9d, r9d",
    "call 8f",
    "mov r13, rax",
    "mov ebx, 3",
    "10: mov eax, 57", // fork
    "call 8f",
    "test eax, eax",
    "jz 11f",
    "dec ebx",
    "jnz 10b",
    "11: mov eax, 1",
    "mov ecx, ebx",
    "shl eax, cl",
    "mov [rsp], rax",
    "mov eax, 203", // sched_setaffinity
    "xor edi, edi",
    "mov esi, 8",
    "mov rdx, rsp",
    "call 8f",
    // The clocks are compared 32 times in each round. [rsp + 512] is the counter.
    "20: mov dword ptr [rsp + 512], 32",
    "21: lock bts dword ptr [r13], 0",
    "jnc 22f",
    "pause",
    "jmp 21b",
    "22: mov edi, 1", // CLOCK_MONOTONIC
    "mov esi, 1",
    "call 30f",
    "mov edi, 7", // CLOCK_BOOTTIME
    "mov esi, 2",
    "call 30f",
    "lfence",
    "rdtsc",
    "shl rdx, 32",
    "or rax, rdx",
    "mov esi, 3",
    "call 31f",
    "mov edx, 0x608",
    "in eax, dx",
    // It has 32 bits, so it can overflow.
    "mov rcx, [r13 + 40]",
    "mov edx, eax",
    "sub edx, ecx",
    "jns 23f",
    "mov esi, 4",
    "call 32f",
    "23: mov [r13 + 40], rax",
    // No fence is needed, because the process sees no other value of the lock.
    "mov dword ptr [r13], 0",
    "dec dword ptr [rsp + 512]",
    "jnz 21b",
    "xor eax, eax", // read
    "mov edi, r12d",
    "lea rsi, [rsp + 64]",
    "mov edx, 8",
    "call 8f",
    "mov qword ptr [rsp], 0",
    "mov qword ptr [rsp + 8], 100000",
    "mov eax, 35", // nanosleep
    "mov rdi, rsp",
    "xor esi, esi",
    "call 8f",
    "test ebx, ebx",
    "jnz 24f",
    "mov edi, r14d",
    "mov r10d, 6",
    "call 35f",
    "mov edi, r15d",
    "mov r10d, 7",
    "call 35f",
    "24: mov edi, 5",
    "call 34f",
    "jmp 20b",
    // Reads the clock `edi`, with the vDSO or a system call. Compares it with the value `esi`.
    "30: push rsi",
    "sub rsp, 24",
    "lea rsi, [rsp]",
    "test dword ptr [rsp + 512 + 40], 1",
    "jz 36f",
    "call rbp",
    "jmp 37f",
    "36: mov eax, 228", // clock_gettime
    "syscall",
    "37: test eax, eax",
    "jnz 9f",
    "imul rax, qword ptr [rsp], 1000000000",
    "add rax, [rsp + 8]",
    "add rsp, 24",
    "pop rsi",
    // Compares `rax` with the value `esi`, and stores it.
    "31: mov rcx, [r13 + rsi * 8 + 8]",
    "cmp rax, rcx",
    "jae 33f",
    "call 32f",
    "33: mov [r13 + rsi * 8 + 8], rax",
    "ret",
    // Tells the kind `esi`, the old value in RCX and the new one in RAX. Keeps RAX.
    "32: push rax",
    "push rcx",
    "mov edi, esi",
    "call 34f",
    "pop rdi",
    "call 34f",
    "mov rdi, [rsp]",
    "call 34f",
    "pop rax",
    "ret",
    // Tells the number in RDI.
    "34: mov rax, rdi",
    "lea edx, [rbx * 4 + 0x700]",
    "out dx, eax",
    "shr rax, 32",
    "out dx, eax",
    "ret",
    // Tells the kind `r10d` and the first number in the file `edi`.
    "35: push r10",
    "mov eax, 17", // pread64
    "lea rsi, [rsp + 80]",
    "mov edx, 128",
    "xor r10d, r10d",
    "call 8f",
    "pop rdi",
    "call 34b",
    "lea rsi, [rsp + 72]",
    "xor edi, edi",
    "38: movzx eax, byte ptr [rsi]",
    "inc rsi",
    "cmp al, 0x20",
    "je 38b",
    "39: sub eax, 0x30",
    "cmp eax, 10",
    "jae 34b",
    "imul rdi, rdi, 10",
    "add rdi, rax",
    "movzx eax, byte ptr [rsi]",
    "inc rsi",
    "jmp 39b",
    // Opens the file `rdi`.
    "7: mov eax, 2",
    "xor esi, esi",
    // Makes a system call, which must not fail.
    "8: syscall",
    "test rax, rax",
    "js 9f",
    "ret",
    // Tells the error, and stops.
    "9: mov r14, rax",
    "mov edi, 8",
    "call 34b",
    "mov rdi, r14",
    "call 34b",
    "40: mov eax, 34", // pause
    "syscall",
    "jmp 40b",
    "60: .asciz \"__vdso_clock_gettime\"",
    "61: .asciz \"/dev\"",
    "62: .asciz \"devtmpfs\"",
    "63: .asciz \"/sys\"",
    "64: .asciz \"sysfs\"",
    "65: .asciz \"/virtio-rng\"",
    "66: .asciz \"\"",
    "67: .asciz \"/dev/hwrng\"",
    "68: .asciz \"/sys/firmware/acpi/interrupts/ff_pwr_btn\"",
    "69: .asciz \"/sys/firmware/acpi/interrupts/sci\"",
);

const CLOCKS: [&str; 4] = ["CLOCK_MONOTONIC", "CLOCK_BOOTTIME", "TSC", "PM timer"];

/// What the processes have told.
#[derive(Debug, Clone, Default)]
pub struct Told {
    parts: [Vec<u32>; CPUS],
    /// How often each process has done everything.
    pub rounds: [u64; CPUS],
    /// How often each clock went back, and by how much at most.
    backwards: [(u64, u64); 4],
    /// How often Linux has seen the power button, and its interrupt.
    pub presses: u64,
    pub interrupts: u64,
    error: Option<i64>,
}

impl Told {
    /// Fails if a clock went back or a process could not go on. The time of kvmclock, which Linux
    /// uses for the first two clocks, can go back by a little, which is counted on its own.
    pub fn check(&self) {
        const SMALL: u64 = 1_000;
        assert_eq!(self.error, None, "a system call has failed\n{self}");
        for (n, (times, most)) in self.backwards.into_iter().enumerate() {
            let allowed = if n < 2 { most < SMALL } else { times == 0 };
            assert!(allowed, "{} goes back\n{self}", CLOCKS[n]);
        }
    }
}

impl fmt::Display for Told {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (name, (times, most)) in CLOCKS.iter().zip(self.backwards) {
            write!(f, "{name} back: {times} times, at most {most}; ")?;
        }
        write!(f, "rounds {:?}, power button {}", self.rounds, self.presses)?;
        write!(f, " with {} interrupts", self.interrupts)
    }
}

/// The device to which the processes write. It stays when the VM is restored.
#[derive(Default)]
pub struct Listener(Mutex<Told>);

impl Listener {
    fn lock(&self) -> MutexGuard<'_, Told> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn told(&self) -> Told {
        self.lock().clone()
    }
}

impl Device for Listener {
    fn read(&self, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
        data.fill(0xff);
        None
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        let cpu = (offset / 4) as usize;
        let value = u32::from_le_bytes(data.try_into().expect("the guest writes 4 bytes"));
        let told = &mut *self.lock();
        let parts = &mut told.parts[cpu];
        parts.push(value);
        if !parts.len().is_multiple_of(2) {
            return None;
        }
        let pairs = parts.as_chunks::<2>().0.iter();
        let numbers: Vec<_> = pairs
            .map(|p| u64::from(p[1]) << 32 | u64::from(p[0]))
            .collect();
        match numbers[..] {
            [5] => told.rounds[cpu] += 1,
            [kind @ 1..=4, old, new] => {
                let (times, most) = &mut told.backwards[kind as usize - 1];
                *times += 1;
                *most = (*most).max(old.wrapping_sub(new));
            }
            [6, count] => told.presses = count,
            [7, count] => told.interrupts = count,
            [8, error] => told.error = Some(error.cast_signed()),
            [1..=4] | [1..=4, _] | [6..=8] => return None,
            _ => panic!("the guest tells {numbers:?}"),
        }
        told.parts[cpu].clear();
        None
    }
}

/// `parameters` come at the end of the command line.
pub fn config(ram: u64, parameters: &str, output: &Output, listener: &Arc<Listener>) -> Config {
    let mut config = busy_linux::config(ram, output);
    let files: [(&str, &[u8]); 2] = [
        ("init", &boot::elf(stress_init())),
        ("virtio-rng", &boot::virtio_rng_module()),
    ];
    config.boot = BootSource::Kernel(Kernel {
        image: boot::kernel(),
        initramfs: boot::cpio_files(&files),
        command_line: format!("console=ttyS0 panic=-1 {parameters}").into_bytes(),
    });
    let listener = Arc::clone(listener);
    config.add_devices = Box::new(move |vm, root, editor| {
        editor.add_ports(PORTS, 4 * VCPUS, Arc::clone(&listener) as _)?;
        add_rng(vm, root)
    });
    config
}
