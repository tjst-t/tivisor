//! Linux with a process on each of 4 CPUs that reads `CLOCK_MONOTONIC` all the time and tells each
//! step that is not small.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tivisor::bus::{ConfigChange, Device};
use tivisor::linux::Kernel;
use tivisor::machine::{BootSource, Config};

use super::boot;
use super::busy_linux::{self, VCPUS};
use super::remote::Output;

const PORTS: u16 = 0x700;
const PORTS_OF_ONE: u32 = 0x20;

// Each process reads the clock with the vDSO and with a system call, and compares each value with
// the one before. If that is later, or more than 100 ms earlier, it writes both values to its ports.
// It also writes the last value now and then. The processes on the CPUs 1 and 3 sleep for a
// millisecond between two rounds, and the others never do.
machine_code!(
    reading_init,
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
    "lea rsi, [rip + 20f]",
    "mov ecx, 21",
    "repe cmpsb",
    "jne 6b",
    "mov rbp, [r8 + 8]",
    "add rbp, rbx",
    "sub rsp, 256",
    "and rsp, -16",
    "mov eax, 172", // iopl, also for the children
    "mov edi, 3",
    "syscall",
    "mov ebx, 3",
    "7: mov eax, 57", // fork
    "syscall",
    "test eax, eax",
    "jz 8f",
    "dec ebx",
    "jnz 7b",
    "8: mov eax, 1",
    "mov ecx, ebx",
    "shl eax, cl",
    "mov [rsp], rax",
    "mov eax, 203", // sched_setaffinity
    "xor edi, edi",
    "mov esi, 8",
    "mov rdx, rsp",
    "syscall",
    "test rax, rax",
    "js 9f",
    "mov r13d, ebx",
    "shl r13d, 5",
    "add r13d, 0x700",
    // How many rounds there are between two values that do not matter.
    "mov r15d, 0x3fff",
    "test ebx, 1",
    "jz 10f",
    "mov r15d, 7",
    "10: xor r14d, r14d",
    "mov eax, 228", // clock_gettime
    "mov edi, 1",   // CLOCK_MONOTONIC
    "mov rsi, rsp",
    "syscall",
    "imul r12, qword ptr [rsp], 1000000000",
    "add r12, [rsp + 8]",
    "11: mov edi, 1",
    "mov rsi, rsp",
    "call rbp",
    "test eax, eax",
    "jnz 9f",
    "xor edi, edi",
    "call 13f",
    "mov eax, 228",
    "mov edi, 1",
    "mov rsi, rsp",
    "syscall",
    "test eax, eax",
    "jnz 9f",
    "mov edi, 1",
    "call 13f",
    "inc r14d",
    "test r14d, r15d",
    "jnz 12f",
    "mov edi, 2",
    "mov r8, r12",
    "call 14f",
    "12: test ebx, 1",
    "jz 11b",
    "mov qword ptr [rsp], 0",
    "mov qword ptr [rsp + 8], 1000000",
    "mov eax, 35", // nanosleep
    "mov rdi, rsp",
    "xor esi, esi",
    "syscall",
    "jmp 11b",
    // Compares the time with the last one.
    "13: mov r8, r12",
    "imul r12, qword ptr [rsp + 8], 1000000000",
    "add r12, [rsp + 16]",
    "mov rax, r12",
    "sub rax, r8",
    "cmp rax, 100000000",
    "ja 14f",
    "ret",
    // Writes the kind in edi, the time in r8 and the one in r12.
    "14: mov edx, r13d",
    "mov eax, edi",
    "out dx, eax",
    "add edx, 4",
    "mov rax, r8",
    "out dx, eax",
    "add edx, 4",
    "shr rax, 32",
    "out dx, eax",
    "add edx, 4",
    "mov rax, r12",
    "out dx, eax",
    "add edx, 4",
    "shr rax, 32",
    "out dx, eax",
    "ret",
    // The guest does not work, so the test waits for nothing.
    "9: ud2",
    "20: .asciz \"__vdso_clock_gettime\"",
);

/// Two values that a process has read one after the other, in nanoseconds.
#[derive(Debug, Clone, Copy)]
pub struct Step {
    pub cpu: usize,
    /// Whether the second one is from a system call and not from the vDSO.
    pub is_from_kernel: bool,
    pub from: u64,
    pub to: u64,
}

impl Step {
    pub fn length(&self) -> i64 {
        self.to.wrapping_sub(self.from).cast_signed()
    }
}

/// What the guest has written. A VM that is restored gets a new one.
#[derive(Default)]
pub struct Times(Mutex<Seen>);

#[derive(Default, Clone)]
pub struct Seen {
    /// What each process is writing. After a restore, the first fields can be missing.
    partial: [[Option<u32>; 5]; VCPUS as usize],
    pub steps: Vec<Step>,
    /// How often each process has told a time without a step.
    pub beats: [usize; VCPUS as usize],
}

impl Times {
    pub fn seen(&self) -> Seen {
        self.0.lock().unwrap().clone()
    }

    /// Whether each process has gone on this often.
    pub fn have_gone_on(&self, times: usize) -> bool {
        self.0.lock().unwrap().beats.iter().all(|b| *b >= times)
    }
}

impl Device for Times {
    fn read(&self, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
        data.fill(0xff);
        None
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        let ports = u64::from(PORTS_OF_ONE);
        let (cpu, field) = ((offset / ports) as usize, (offset % ports / 4) as usize);
        let value = u32::from_le_bytes(data.try_into().expect("the guest writes 4 bytes"));
        let mut seen = self.0.lock().unwrap();
        seen.partial[cpu][field] = Some(value);
        if field != 4 {
            return None;
        }
        let fields = std::mem::take(&mut seen.partial[cpu]);
        if let [Some(kind), Some(a), Some(b), Some(c), Some(d)] = fields {
            let join = |low: u32, high: u32| u64::from(high) << 32 | u64::from(low);
            match kind {
                2 => seen.beats[cpu] += 1,
                _ => seen.steps.push(Step {
                    cpu,
                    is_from_kernel: kind == 1,
                    from: join(a, b),
                    to: join(c, d),
                }),
            }
        }
        None
    }
}

/// `parameters` come at the end of the command line.
pub fn config(ram: u64, parameters: &str, output: &Output, times: &Arc<Times>) -> Config {
    let mut config = busy_linux::config(ram, output);
    config.boot = BootSource::Kernel(Kernel {
        image: boot::kernel(),
        initramfs: boot::cpio("init", &boot::elf(reading_init())),
        command_line: format!("console=ttyS0 panic=-1 {parameters}").into_bytes(),
    });
    let times = Arc::clone(times);
    config.add_devices = Box::new(move |_, _, editor| {
        editor.add_ports(PORTS, PORTS_OF_ONE * VCPUS, Arc::clone(&times) as _)?;
        Ok(())
    });
    config
}

/// Sorts the steps of a guest whose clocks were advanced by this: those over all of it, of which
/// each process makes one, and those that no working clock makes. A busy host causes short ones too,
/// which are left out.
///
/// Each process only compares the times on its own CPU, and does not read them at the moment of the
/// restore. So this does not find an error of some milliseconds. `clock.rs` does, for each CPU.
pub fn sort_steps(steps: &[Step], advanced: Duration) -> (Vec<Step>, Vec<Step>) {
    /// More than a busy host needs, but far less than the error of Linux (S-T3).
    const LATE: i64 = 100_000_000_000;
    // Linux calculates with rounded frequencies, so its clock is a little fast or slow.
    let tolerance = Duration::from_millis(1) + advanced / 1_000_000;
    let least = (advanced - tolerance).as_nanos() as i64;
    let steps = steps.iter().filter(|s| !(0..LATE).contains(&s.length()));
    steps.partition(|s| (least..least + LATE).contains(&s.length()))
}
