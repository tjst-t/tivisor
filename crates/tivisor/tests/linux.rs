//! Boots a real Linux kernel.
//!
//! The kernel is not in the repository. `scripts/fetch-test-kernel.sh` fetches it.
//! Without it, these tests fail rather than being skipped.

use std::io::{self, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tivisor::address_map::{AddressMap, RegionKind};
use tivisor::bus::{Bus, BusEditor, ConfigChange, Device, DeviceBus};
use tivisor::clock::ClockError;
use tivisor::control::{Control, ControlEnd};
use tivisor::host::Host;
use tivisor::linux::{self, LinuxBoot};
use tivisor::pci::PciRoot;
use tivisor::power::PowerManagement;
use tivisor::rtc::Rtc;
use tivisor::saved::{Contents, MachineVersion, SavedId, SavedState};
use tivisor::serial::{self, Serial};
use tivisor::topology::Topology;
use tivisor::vcpu::Stop;
use tivisor::vcpu_threads::VcpuThreads;
use tivisor::vm::{Vm, VmBuilder};
use tivisor::vmgenid::{self, GenerationId};

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/saved_state.rs"]
mod saved_state;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/pci.rs"]
mod test_device;
#[path = "common/wait.rs"]
mod wait;
use boot::{cpio, cpio_files, elf, generation_id_module, has_no_problems, kernel, program_output};
use test_device::{MsixSerial, TestDevice};

const MIB: u64 = 1 << 20;
const TIMEOUT: Duration = Duration::from_secs(60);

// The only program in the initramfs. A failed system call ends it with the error
// number, and the kernel panic that follows shows that number.
machine_code!(
    init,
    "lea rsi, [rip + 5f]",
    "mov edx, 23",
    "call 2f",
    // Write 100 lines and wait each time until the driver has sent everything.
    "mov ebx, 100",
    "10: lea rsi, [rip + 11f]",
    "mov edx, 22",
    "call 2f",
    "mov eax, 16", // ioctl
    "mov edi, 1",
    "mov esi, 0x5409", // TCSBRK, with an argument that means tcdrain
    "mov edx, 1",
    "call 4f",
    "dec ebx",
    "jnz 10b",
    // Print /proc/interrupts.
    "mov eax, 83", // mkdir
    "lea rdi, [rip + 12f]",
    "xor esi, esi",
    "call 4f",
    "mov eax, 165", // mount
    "lea rdi, [rip + 13f]",
    "lea rsi, [rip + 12f]",
    "mov rdx, rdi",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "call 4f",
    "mov eax, 2", // open
    "lea rdi, [rip + 14f]",
    "xor esi, esi",
    "call 4f",
    "mov ebx, eax",
    "sub rsp, 4096",
    "15: xor eax, eax", // read
    "mov edi, ebx",
    "mov rsi, rsp",
    "mov edx, 4096",
    "call 4f",
    "mov edx, eax",
    "mov rsi, rsp",
    "test eax, eax",
    "jz 16f",
    "call 2f",
    "jmp 15b",
    "16:",
    // Sleep for 100 ms, which needs the timer interrupt.
    "mov eax, 35", // nanosleep
    "lea rdi, [rip + 7f]",
    "xor esi, esi",
    "call 4f",
    "lea rsi, [rip + 6f]",
    "mov edx, 22",
    "call 2f",
    "8: mov eax, 34", // pause
    "syscall",
    "jmp 8b",
    // Writes `edx` bytes at `rsi` to the console.
    "2: mov eax, 1",
    "xor edi, edi",
    "jmp 4f",
    // Makes a system call and ends the program if it fails.
    "4: syscall",
    "test rax, rax",
    "js 9f",
    "ret",
    "9: neg eax",
    "mov edi, eax",
    "mov eax, 60", // exit
    "syscall",
    "5: .ascii \"TiVisor: init started.\\n\"",
    "6: .ascii \"TiVisor: timer works.\\n\"",
    "11: .ascii \"TiVisor: serial test.\\n\"",
    "12: .asciz \"/proc\"",
    "13: .asciz \"proc\"",
    "14: .asciz \"/proc/interrupts\"",
    ".balign 8",
    "7: .quad 0, 100000000",
);

// Reports each press of the power button, and turns the power off after the second.
machine_code!(
    power_init,
    "mov eax, 165", // mount
    "lea rdi, [rip + 13f]",
    "lea rsi, [rip + 12f]",
    "mov rdx, rdi",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "call 4f",
    "mov eax, 2", // open
    "lea rdi, [rip + 14f]",
    "xor esi, esi",
    "call 4f",
    "mov ebx, eax",
    "mov r12d, 2",
    "sub rsp, 4096",
    "lea rsi, [rip + 5f]",
    "mov edx, 16",
    "call 2f",
    "3: xor eax, eax", // read one event
    "mov edi, ebx",
    "mov rsi, rsp",
    "mov edx, 24",
    "call 4f",
    "cmp dword ptr [rsp + 16], 0x740001", // EV_KEY, KEY_POWER
    "jne 3b",
    "cmp dword ptr [rsp + 20], 1", // pressed
    "jne 3b",
    "lea rsi, [rip + 6f]",
    "mov edx, 18",
    "call 2f",
    "dec r12d",
    "jnz 3b",
    // Print /proc/interrupts.
    "mov eax, 83", // mkdir
    "lea rdi, [rip + 15f]",
    "xor esi, esi",
    "call 4f",
    "mov eax, 165", // mount
    "lea rdi, [rip + 16f]",
    "lea rsi, [rip + 15f]",
    "mov rdx, rdi",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "call 4f",
    "mov eax, 2", // open
    "lea rdi, [rip + 17f]",
    "xor esi, esi",
    "call 4f",
    "mov ebx, eax",
    "7: xor eax, eax", // read
    "mov edi, ebx",
    "mov rsi, rsp",
    "mov edx, 4096",
    "call 4f",
    "mov edx, eax",
    "mov rsi, rsp",
    "test eax, eax",
    "jz 8f",
    "call 2f",
    "jmp 7b",
    "8: mov eax, 169", // reboot
    "mov edi, 0xfee1dead",
    "mov esi, 672274793",
    "mov edx, 0x4321fedc", // LINUX_REBOOT_CMD_POWER_OFF
    "call 4f",
    "ud2",
    // Writes `edx` bytes at `rsi` to the console.
    "2: mov eax, 1",
    "xor edi, edi",
    // Makes a system call and ends the program if it fails.
    "4: syscall",
    "test rax, rax",
    "js 9f",
    "ret",
    "9: neg eax",
    "mov edi, eax",
    "mov eax, 60", // exit
    "syscall",
    "5: .ascii \"TiVisor: ready.\\n\"",
    "6: .ascii \"TiVisor: pressed.\\n\"",
    "12: .asciz \"/dev\"",
    "13: .asciz \"devtmpfs\"",
    "14: .asciz \"/dev/input/event0\"",
    "15: .asciz \"/proc\"",
    "16: .asciz \"proc\"",
    "17: .asciz \"/proc/interrupts\"",
);

// Loads the driver for the VM Generation ID, and reports each press of the power button.
machine_code!(
    generation_init,
    "mov eax, 165", // mount
    "lea rdi, [rip + 13f]",
    "lea rsi, [rip + 12f]",
    "mov rdx, rdi",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "call 4f",
    "mov eax, 2", // open
    "lea rdi, [rip + 15f]",
    "xor esi, esi",
    "call 4f",
    "mov edi, eax",
    "mov eax, 313", // finit_module
    "lea rsi, [rip + 16f]",
    "mov edx, 4", // MODULE_INIT_COMPRESSED_FILE
    "call 4f",
    "mov eax, 2", // open
    "lea rdi, [rip + 14f]",
    "xor esi, esi",
    "call 4f",
    "mov ebx, eax",
    "sub rsp, 32",
    "lea rsi, [rip + 5f]",
    "mov edx, 16",
    "call 2f",
    "3: xor eax, eax", // read one event
    "mov edi, ebx",
    "mov rsi, rsp",
    "mov edx, 24",
    "call 4f",
    "cmp dword ptr [rsp + 16], 0x740001", // EV_KEY, KEY_POWER
    "jne 3b",
    "cmp dword ptr [rsp + 20], 1", // pressed
    "jne 3b",
    "lea rsi, [rip + 6f]",
    "mov edx, 18",
    "call 2f",
    "jmp 3b",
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
    "5: .ascii \"TiVisor: ready.\\n\"",
    "6: .ascii \"TiVisor: pressed.\\n\"",
    "12: .asciz \"/dev\"",
    "13: .asciz \"devtmpfs\"",
    "14: .asciz \"/dev/input/event0\"",
    "15: .asciz \"/vmgenid.ko.zst\"",
    "16: .asciz \"\"",
);

// Enables the device in slot 5, checks the ID in each BAR, and writes to offset 8 of it.
machine_code!(
    bar_init,
    "mov eax, 83", // mkdir
    "lea rdi, [rip + 12f]",
    "xor esi, esi",
    "call 4f",
    "mov eax, 165", // mount
    "lea rdi, [rip + 13f]",
    "lea rsi, [rip + 12f]",
    "mov rdx, rdi",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "call 4f",
    "mov eax, 80", // chdir
    "lea rdi, [rip + 14f]",
    "call 4f",
    "lea rdi, [rip + 15f]",
    "call 3f",
    "mov edi, eax",
    "mov eax, 1", // write
    "lea rsi, [rip + 16f]",
    "mov edx, 1",
    "call 4f",
    "lea rdi, [rip + 17f]",
    "mov ebx, 0x32323232",
    "call 7f",
    "lea rdi, [rip + 19f]",
    "mov ebx, 0x64646464",
    "call 7f",
    // The ports are read and written through the file.
    "lea rdi, [rip + 18f]",
    "call 3f",
    "mov ebx, eax",
    "push 0",
    "mov eax, 17", // pread64
    "mov edi, ebx",
    "mov rsi, rsp",
    "mov edx, 4",
    "xor r10d, r10d",
    "call 4f",
    "mov edi, 200",
    "cmp dword ptr [rsp], 5",
    "jne 10f",
    "mov dword ptr [rsp], 0x10101010",
    "mov eax, 18", // pwrite64
    "mov edi, ebx",
    "mov rsi, rsp",
    "mov edx, 4",
    "mov r10d, 8",
    "call 4f",
    "mov eax, 1",
    "xor edi, edi",
    "lea rsi, [rip + 5f]",
    "mov edx, 20",
    "call 4f",
    "8: mov eax, 34", // pause
    "syscall",
    "jmp 8b",
    // Opens the file at `rdi` for reading and writing.
    "3: mov eax, 2",
    "mov esi, 2",
    "jmp 4f",
    // Maps the file at `rdi`, checks the ID and writes `ebx`.
    "7: call 3b",
    "mov r8d, eax",
    "mov eax, 9", // mmap
    "xor edi, edi",
    "mov esi, 4096",
    "mov edx, 3",
    "mov r10d, 1",
    "xor r9d, r9d",
    "call 4f",
    "mov edi, 201",
    "cmp dword ptr [rax], 5",
    "jne 10f",
    "mov [rax + 8], ebx",
    "mov edi, 202",
    "cmp [rax + 8], ebx",
    "jne 10f",
    "ret",
    // Makes a system call and ends the program if it fails.
    "4: syscall",
    "test rax, rax",
    "js 9f",
    "ret",
    "9: neg eax",
    "mov edi, eax",
    "10: mov eax, 60", // exit
    "syscall",
    "5: .ascii \"TiVisor: BARs work.\\n\"",
    "12: .asciz \"/sys\"",
    "13: .asciz \"sysfs\"",
    "14: .asciz \"/sys/bus/pci/devices/0000:00:05.0\"",
    "15: .asciz \"enable\"",
    "16: .ascii \"1\"",
    "17: .asciz \"resource0\"",
    "18: .asciz \"resource1\"",
    "19: .asciz \"resource2\"",
);

// Prints the time of the clock, sets it to the last second of a February without a leap
// day, and prints it again after 0.7 s.
machine_code!(
    clock_init,
    "lea r12, [rip + 12f]",
    "lea r13, [rip + 13f]",
    "call 3f",
    "lea r12, [rip + 14f]",
    "lea r13, [rip + 15f]",
    "call 3f",
    "call 7f",
    "mov eax, 2", // open
    "lea rdi, [rip + 16f]",
    "xor esi, esi",
    "call 4f",
    "mov edi, eax",
    "mov eax, 16",         // ioctl
    "mov esi, 0x4024700a", // RTC_SET_TIME
    "lea rdx, [rip + 18f]",
    "call 4f",
    "mov eax, 35", // nanosleep
    "lea rdi, [rip + 19f]",
    "xor esi, esi",
    "call 4f",
    "call 7f",
    "lea rsi, [rip + 5f]",
    "mov edx, 20",
    "call 2f",
    "8: mov eax, 34", // pause
    "syscall",
    "jmp 8b",
    // Creates the directory `r12` and mounts the file system `r13` there.
    "3: mov eax, 83", // mkdir
    "mov rdi, r12",
    "xor esi, esi",
    "syscall",      // fails if it exists
    "mov eax, 165", // mount
    "mov rdi, r13",
    "mov rsi, r12",
    "mov rdx, r13",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "jmp 4f",
    // Prints the time in seconds since 1970.
    "7: lea rsi, [rip + 6f]",
    "mov edx, 15",
    "call 2f",
    "mov eax, 2", // open
    "lea rdi, [rip + 17f]",
    "xor esi, esi",
    "call 4f",
    "sub rsp, 64",
    "mov edi, eax",
    "xor eax, eax", // read
    "mov rsi, rsp",
    "mov edx, 64",
    "call 4f",
    "mov edx, eax",
    "mov rsi, rsp",
    "call 2f",
    "add rsp, 64",
    "ret",
    // Writes `edx` bytes at `rsi` to the console.
    "2: mov eax, 1",
    "xor edi, edi",
    // Makes a system call and ends the program if it fails.
    "4: syscall",
    "test rax, rax",
    "js 9f",
    "ret",
    "9: neg eax",
    "mov edi, eax",
    "mov eax, 60", // exit
    "syscall",
    "5: .ascii \"TiVisor: clock set.\\n\"",
    "6: .ascii \"TiVisor: clock \"",
    "12: .asciz \"/sys\"",
    "13: .asciz \"sysfs\"",
    "14: .asciz \"/dev\"",
    "15: .asciz \"devtmpfs\"",
    "16: .asciz \"/dev/rtc0\"",
    "17: .asciz \"/sys/class/rtc/rtc0/since_epoch\"",
    ".balign 8",
    "18: .long 59, 59, 23, 28, 1, 200, 0, 0, 0", // 2100-02-28 23:59:59
    ".balign 8",
    "19: .quad 0, 700000000",
);

// Makes the PM timer the clock of the kernel, and tells the device at `CLOCK_PORT` the
// time every 10 ms until that device has seen enough.
machine_code!(
    pm_timer_init,
    "mov eax, 83", // mkdir
    "lea rdi, [rip + 12f]",
    "xor esi, esi",
    "call 4f",
    "mov eax, 165", // mount
    "lea rdi, [rip + 13f]",
    "lea rsi, [rip + 12f]",
    "mov rdx, rdi",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "call 4f",
    "mov eax, 2", // open
    "lea rdi, [rip + 14f]",
    "mov esi, 1",
    "call 4f",
    "mov edi, eax",
    "mov eax, 1", // write
    "lea rsi, [rip + 15f]",
    "mov edx, 7",
    "call 4f",
    "mov eax, 173", // ioperm
    "mov edi, 0xf4",
    "mov esi, 4",
    "mov edx, 1",
    "call 4f",
    "sub rsp, 16",
    "3: mov edx, 0xf4",
    "out dx, al",   // before reading the clock
    "mov eax, 228", // clock_gettime
    "mov edi, 4",   // CLOCK_MONOTONIC_RAW
    "mov rsi, rsp",
    "call 4f",
    "imul rax, [rsp], 1000000000",
    "add rax, [rsp + 8]",
    "mov edx, 0xf4",
    "out dx, eax", // after reading it, with the lower half
    "shr rax, 32",
    "out dx, eax",
    "in al, dx",
    "test al, al",
    "jnz 7f",
    "mov eax, 35", // nanosleep
    "lea rdi, [rip + 16f]",
    "xor esi, esi",
    "call 4f",
    "jmp 3b",
    "7: mov eax, 1", // write
    "xor edi, edi",
    "lea rsi, [rip + 5f]",
    "mov edx, 25",
    "call 4f",
    "8: mov eax, 34", // pause
    "syscall",
    "jmp 8b",
    // Makes a system call and ends the program if it fails.
    "4: syscall",
    "test rax, rax",
    "js 9f",
    "ret",
    "9: neg eax",
    "mov edi, eax",
    "mov eax, 60", // exit
    "syscall",
    "5: .ascii \"TiVisor: clock compared.\\n\"",
    "12: .asciz \"/sys\"",
    "13: .asciz \"sysfs\"",
    "14: .asciz \"/sys/devices/system/clocksource/clocksource0/current_clocksource\"",
    "15: .ascii \"acpi_pm\"",
    ".balign 8",
    "16: .quad 0, 10000000",
);

// Moves the interrupt of the serial port, which uses MSI-X, 400 times to the next of 4 CPUs.
// Each time, it sends lines until that CPU has counted one more interrupt, and waits after
// each line until the driver has sent everything.
//
// One line is usually not enough. When an interrupt arrives while Linux still handles the last
// one, the CPU that received it does not count it. Linux also moves the interrupt later than it
// was told to. With one line for each move, that can go on until the end for one CPU. After a
// line that was not counted, the program lets Linux finish the last interrupt. Otherwise one
// move can need any number of lines.
machine_code!(
    msix_init,
    "sub rsp, 4096",
    "mov rbp, rsp",
    "lea rdi, [rip + 12f]",
    "lea rsi, [rip + 13f]",
    "call 3f",
    "mov eax, 83", // mkdir
    "lea rdi, [rip + 14f]",
    "xor esi, esi",
    "call 4f",
    "lea rdi, [rip + 14f]",
    "lea rsi, [rip + 15f]",
    "call 3f",
    "mov eax, 83",
    "lea rdi, [rip + 22f]",
    "xor esi, esi",
    "call 4f",
    "lea rdi, [rip + 22f]",
    "lea rsi, [rip + 23f]",
    "call 3f",
    "mov eax, 2", // open
    "lea rdi, [rip + 16f]",
    "mov esi, 0x101", // O_WRONLY | O_NOCTTY
    "call 4f",
    "mov r12d, eax",
    "mov eax, 2",
    "lea rdi, [rip + 17f]",
    "mov esi, 1",
    "call 4f",
    "mov r13d, eax",
    "mov eax, 2",
    "lea rdi, [rip + 24f]",
    "xor esi, esi",
    "call 4f",
    "mov r14d, eax",
    "mov ebx, 400",
    "5: mov eax, 1", // write
    "mov edi, r13d",
    "mov esi, ebx",
    "and esi, 3",
    "lea rdx, [rip + 18f]",
    "add rsi, rdx",
    "mov edx, 1",
    "call 4f",
    "call 26f",
    "mov r15d, eax",
    "jmp 25f",
    "30: mov eax, 35", // nanosleep
    "lea rdi, [rip + 31f]",
    "xor esi, esi",
    "call 4f",
    "25: mov eax, 1",
    "mov edi, r12d",
    "lea rsi, [rip + 19f]",
    "mov edx, 12",
    "call 4f",
    "mov eax, 16", // ioctl
    "mov edi, r12d",
    "mov esi, 0x5409", // TCSBRK, with an argument that means tcdrain
    "mov edx, 1",
    "call 4f",
    "call 26f",
    "cmp eax, r15d",
    "je 30b",
    "dec ebx",
    "jnz 5b",
    // Print /proc/interrupts.
    "mov eax, 2",
    "lea rdi, [rip + 20f]",
    "xor esi, esi",
    "call 4f",
    "mov ebx, eax",
    "6: xor eax, eax", // read
    "mov edi, ebx",
    "mov rsi, rbp",
    "mov edx, 4096",
    "call 4f",
    "mov edx, eax",
    "mov rsi, rbp",
    "test eax, eax",
    "jz 7f",
    "call 2f",
    "jmp 6b",
    // Closing the port frees the interrupt.
    "7: mov eax, 3",
    "mov edi, r12d",
    "call 4f",
    "lea rsi, [rip + 21f]",
    "mov edx, 21",
    "call 2f",
    "8: mov eax, 34", // pause
    "syscall",
    "jmp 8b",
    // Reads how many interrupts CPU `ebx & 3` has counted. The numbers are separated by commas.
    "26: mov eax, 17", // pread64
    "mov edi, r14d",
    "mov rsi, rbp",
    "mov edx, 4096",
    "xor r10d, r10d",
    "call 4f",
    "mov rsi, rbp",
    "mov ecx, ebx",
    "and ecx, 3",
    "27: xor eax, eax",
    "28: movzx edx, byte ptr [rsi]",
    "inc rsi",
    "sub edx, 48",
    "cmp edx, 9",
    "ja 29f",
    "imul eax, eax, 10",
    "add eax, edx",
    "jmp 28b",
    "29: dec ecx",
    "jns 27b",
    "ret",
    // Writes `edx` bytes at `rsi` to the console.
    "2: mov eax, 1",
    "xor edi, edi",
    "jmp 4f",
    // Mounts the file system `rsi` at `rdi`.
    "3: mov eax, 165",
    "mov rdx, rsi",
    "xchg rsi, rdi",
    "xor r10d, r10d",
    "xor r8d, r8d",
    // Makes a system call and ends the program if it fails.
    "4: syscall",
    "test rax, rax",
    "js 9f",
    "ret",
    "9: neg eax",
    "mov edi, eax",
    "mov eax, 60", // exit
    "syscall",
    "12: .asciz \"/dev\"",
    "13: .asciz \"devtmpfs\"",
    "14: .asciz \"/proc\"",
    "15: .asciz \"proc\"",
    "16: .asciz \"/dev/ttyS4\"",
    "17: .asciz \"/proc/irq/24/smp_affinity\"",
    "18: .ascii \"1248\"",
    "19: .ascii \"MSI-X works\\n\"",
    "20: .asciz \"/proc/interrupts\"",
    "21: .ascii \"TiVisor: MSI-X works.\\n\"",
    "22: .asciz \"/sys\"",
    "23: .asciz \"sysfs\"",
    "24: .asciz \"/sys/kernel/irq/24/per_cpu_count\"",
    ".balign 8",
    "31: .quad 0, 1000000",
);

struct Channel(mpsc::Sender<Vec<u8>>);

impl Write for Channel {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.send(data.to_vec()).map_err(io::Error::other)?;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Counts the accesses to PCI configuration space, and can hide one of the two ways.
#[derive(Default)]
struct PciAccess {
    hide_ports: bool,
    ports: AtomicU32,
    mmconfig: AtomicU32,
    /// Requests to place the BARs again.
    updates: AtomicU32,
    /// The device in slot 5, once the guest runs.
    device: OnceLock<Arc<TestDevice>>,
    /// An additional device at `CLOCK_PORT`.
    clock: Option<Arc<ClockCheck>>,
    /// Whether slot 7 has a serial port with MSI-X, and that port once the guest runs.
    with_serial: bool,
    serial: OnceLock<Arc<MsixSerial>>,
}

const CLOCK_PORT: u16 = 0xf4;

/// Compares a clock of the guest with the clock of the host.
///
/// The guest reads its clock between two writes, so the time of the host at that moment is
/// between those of the writes. However slow the host is, this stays true. Delays only
/// make a comparison less exact, and the best of many counts.
#[derive(Default)]
struct ClockCheck(Mutex<Samples>);

#[derive(Default)]
struct Samples {
    /// Host time of the last writes, in nanoseconds.
    writes: Vec<i128>,
    low: u32,
    last: i128,
    /// When the measurement began.
    start: Option<i128>,
    first: Difference,
    second: Difference,
    done: bool,
}

/// Limits for the time of the guest minus the time of the host.
#[derive(Debug, Clone, Copy)]
struct Difference {
    min: i128,
    max: i128,
}

impl Default for Difference {
    fn default() -> Self {
        Self {
            min: i128::MIN / 4,
            max: i128::MAX / 4,
        }
    }
}

impl Difference {
    /// Uses one more reading of the clock.
    fn update(&mut self, guest: i128, [before, after]: [i128; 2]) {
        self.min = self.min.max(guest - after);
        self.max = self.max.min(guest - before);
    }

    fn is_exact(self) -> bool {
        self.max - self.min < 1_000_000
    }
}

impl Samples {
    /// How long after the first reading the second group begins. The 24 bits that Linux uses
    /// wrap around within 4.7 s.
    const SPAN: i128 = 6_000_000_000;
    const GROUP: i128 = 1_000_000_000;
    /// Linux loses time if it does not run for 4.7 s. That is no error of the timer.
    const LONGEST_GAP: i128 = 2_000_000_000;

    fn add(&mut self, guest: i128, host: [i128; 2]) {
        if host[1] - self.last > Self::LONGEST_GAP {
            self.start = None;
        }
        self.last = host[1];
        let Some(start) = self.start else {
            self.start = Some(host[0]);
            self.first = Difference::default();
            self.second = Difference::default();
            self.first.update(guest, host);
            return;
        };
        // Two groups of readings, with a pause between them. A slow host gets more time.
        let elapsed = host[0] - start;
        if elapsed < Self::GROUP || !self.first.is_exact() {
            self.first.update(guest, host);
        } else if elapsed > Self::SPAN {
            self.second.update(guest, host);
            self.done = elapsed > Self::SPAN + Self::GROUP && self.second.is_exact();
        }
    }
}

impl Device for ClockCheck {
    fn read(&self, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
        data[0] = self.0.lock().unwrap().done.into();
        None
    }

    fn write(&self, _: u64, data: &[u8]) -> Option<ConfigChange> {
        let now = raw_time();
        let mut samples = self.0.lock().unwrap();
        samples.writes.push(now);
        let Ok(bytes) = data.try_into() else {
            return None;
        };
        let half = u32::from_le_bytes(bytes);
        match samples.writes[..] {
            [_, _] => samples.low = half,
            [before, after, _] => {
                samples.writes.clear();
                let guest = i128::from(half) << 32 | i128::from(samples.low);
                samples.add(guest, [before, after]);
            }
            _ => panic!("unexpected write"),
        }
        None
    }
}

/// The clock of the host that nobody corrects, in nanoseconds.
fn raw_time() -> i128 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is valid for writes.
    let result = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &raw mut time) };
    assert_eq!(result, 0);
    i128::from(time.tv_sec) * 1_000_000_000 + i128::from(time.tv_nsec)
}

struct PciWatch(DeviceBus, Arc<PciAccess>);

impl PciWatch {
    /// Whether the access may reach the device.
    fn port(&self, port: u16) -> bool {
        let config = (0xcf8..0xd00).contains(&port);
        if config {
            self.1.ports.fetch_add(1, Ordering::Relaxed);
        }
        !(config && self.1.hide_ports)
    }

    fn mmio(&self, address: u64) {
        if (0xe000_0000..0xf000_0000).contains(&address) {
            self.1.mmconfig.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn count(&self, change: Option<ConfigChange>) -> Option<ConfigChange> {
        if let Some(ConfigChange::UpdatePci(_)) = change {
            self.1.updates.fetch_add(1, Ordering::Relaxed);
        }
        change
    }
}

impl Bus for PciWatch {
    fn port_read(&self, port: u16, data: &mut [u8]) -> Option<ConfigChange> {
        self.port(port).then(|| self.0.port_read(port, data))?
    }
    fn port_write(&self, port: u16, data: &[u8]) -> Option<ConfigChange> {
        self.count(self.port(port).then(|| self.0.port_write(port, data))?)
    }
    fn mmio_read(&self, address: u64, data: &mut [u8]) -> Option<ConfigChange> {
        self.mmio(address);
        self.0.mmio_read(address, data)
    }
    fn mmio_write(&self, address: u64, data: &[u8]) -> Option<ConfigChange> {
        self.mmio(address);
        self.count(self.0.mmio_write(address, data))
    }
}

/// Adds two devices that no driver uses, and does what firmware would do.
fn attach_pci(map: &AddressMap, editor: &mut BusEditor) -> [Arc<TestDevice>; 2] {
    attach_pci_to(PciRoot::new(), map, editor)
}

/// The same, with a root that can already have other devices.
fn attach_pci_to(
    mut root: PciRoot,
    map: &AddressMap,
    editor: &mut BusEditor,
) -> [Arc<TestDevice>; 2] {
    let devices = TestDevice::add_two(&mut root);
    root.configure(map).unwrap();
    root.attach(editor).unwrap();
    devices
}

/// How a guest ended.
#[derive(Debug, PartialEq, Eq)]
struct End {
    vcpu: Stop,
    control: ControlEnd,
}

#[derive(Debug, Clone, Copy)]
struct Machine {
    ram: u64,
    vcpus: u32,
}

const SMALL: Machine = Machine {
    ram: 256 * MIB,
    vcpus: 1,
};

/// Boots until the program prints `end`. Returns the output.
fn boot_until(
    machine: Machine,
    initramfs: &[u8],
    command_line: &str,
    pci: &Arc<PciAccess>,
    end: &str,
) -> String {
    let watch = |text: &str, _: &mut Controls| text.contains(end);
    let (ended, text) = run(machine, initramfs, command_line, pci, watch);
    assert_eq!(ended, ControlEnd::Unused, "{text}");
    let found = program_output(&text).contains(end);
    let serial = pci.serial.get();
    let serial = serial.map(|s| (s.output().len(), s.msix.lost_messages()));
    assert!(
        found,
        "{end:?} did not appear, with (sent bytes, lost messages) {serial:?}:\n{text}"
    );
    text
}

#[test]
fn messages_of_the_kernel_are_removed_anywhere() {
    let program = "a [1] [ 2.5] b\r\n....\r\nend\r\n";
    let message = "[   12.345678] clocksource: [x] took ..... long\r\n";
    assert_eq!(program_output(program), program);
    for place in 0..=program.len() {
        let (before, after) = program.split_at(place);
        for messages in [1, 2] {
            let text = before.to_owned() + &message.repeat(messages) + after;
            assert_eq!(program_output(&text), program, "{text:?}");
        }
    }
    let large = "[123456.000001] x\r\n";
    assert_eq!(program_output(&format!(".{large}.")), "..");
    // The end of the message has not arrived yet.
    assert_eq!(program_output("..[   12.345678] clock"), "..");
}

/// What a test can do while the guest runs.
struct Controls {
    vm: Vm,
    power: Arc<PowerManagement>,
    rtc: Arc<Rtc>,
    serial: Arc<Serial<Channel>>,
    threads: VcpuThreads,
    output: mpsc::Receiver<Vec<u8>>,
    /// Everything that was received from `output`.
    text: Vec<u8>,
}

impl Controls {
    fn receive_output(&mut self) {
        self.text.extend(self.output.try_iter().flatten());
    }

    /// The output of the programs until now, also what `run` has not seen yet.
    fn program_output(&mut self) -> String {
        self.receive_output();
        program_output(&String::from_utf8_lossy(&self.text))
    }
}

/// Boots until the guest ends itself, the time is over, or `watch` returns true. That
/// function is called with all output of the programs each time there is more.
fn run(
    machine: Machine,
    initramfs: &[u8],
    command_line: &str,
    pci: &Arc<PciAccess>,
    mut watch: impl FnMut(&str, &mut Controls) -> bool,
) -> (ControlEnd, String) {
    let host = Host::open().expect("these tests need a host that passes `tivisor check`");
    let bits = host.guest_address_bits().unwrap();
    let map = AddressMap::direct_boot(machine.ram, bits).unwrap();
    let vm = VmBuilder::new(&host, &map, Topology::one_package(machine.vcpus))
        .unwrap()
        .build();
    let mut vcpus = vm.create_vcpus().unwrap();
    let kernel = kernel();
    let source = LinuxBoot {
        kernel: &kernel,
        initramfs,
        command_line: command_line.as_bytes(),
        generation_id: Some(FIRST_ID),
    };
    let load = Instant::now();
    linux::boot(&vm, &mut vcpus, &source).unwrap();
    println!("loaded in {:?}", load.elapsed());

    let (sender, output) = mpsc::channel();
    let (bus, mut editor) = DeviceBus::new(map.clone());
    vm.interrupts().attach(&mut editor).unwrap();
    let power = PowerManagement::attach(vm.interrupts(), &mut editor).unwrap();
    let rtc = Rtc::attach(&mut editor, 0).unwrap();
    let mut root = PciRoot::new();
    if pci.with_serial {
        let serial = Arc::new(MsixSerial::new(vm.interrupts()));
        root.add(7, Arc::<MsixSerial>::clone(&serial)).unwrap();
        assert!(pci.serial.set(serial).is_ok());
    }
    let [device, _] = attach_pci_to(root, &map, &mut editor);
    assert!(pci.device.set(device).is_ok());
    if let Some(clock) = &pci.clock {
        // The guest writes 4 bytes at the port.
        editor
            .add_ports(CLOCK_PORT, 4, Arc::<ClockCheck>::clone(clock))
            .unwrap();
    }
    let irq = vm.interrupts().line(serial::COM1_IRQ);
    let serial = Arc::new(Serial::new(Channel(sender), irq));
    editor
        .add_ports(
            serial::COM1,
            serial::PORTS,
            Arc::<Serial<Channel>>::clone(&serial),
        )
        .unwrap();
    let bus = Arc::new(PciWatch(bus, Arc::clone(pci)));
    let (handle, control) = Control::new(editor);
    let control = std::thread::spawn(move || control.run());

    let start = Instant::now();
    let threads = VcpuThreads::new(vcpus, bus, handle).unwrap();
    let mut controls = Controls {
        vm,
        power,
        rtc,
        serial,
        threads,
        output,
        text: Vec::new(),
    };
    let watched = stuck::Threads::new(&mut controls.threads);
    controls.threads.resume(TIMEOUT).unwrap();
    let mut last_output = start;
    // How long the guest printed nothing, and how much it had printed before.
    let mut longest_silence = (Duration::ZERO, 0);
    let mut done = false;
    let mut patience = stuck::Patience::new(&watched, TIMEOUT);
    let mut silence = stuck::Silence::new();
    // The control thread returns in every case in which the VM ends.
    while !control.is_finished() && !patience.is_over(&watched) {
        if let Ok(data) = controls.output.recv_timeout(Duration::from_millis(100)) {
            longest_silence = longest_silence.max((last_output.elapsed(), controls.text.len()));
            last_output = Instant::now();
            silence.ends(&mut patience, &watched);
            controls.text.extend(data);
            let program = controls.program_output();
            if watch(&program, &mut controls) {
                done = true;
                break;
            }
        }
    }
    if !done && !control.is_finished() {
        println!(
            "The guest is not done after {:?}, and printed nothing for {:?}.",
            start.elapsed(),
            last_output.elapsed()
        );
        let Controls {
            threads,
            output,
            text,
            ..
        } = &mut controls;
        let bytes = || {
            text.extend(output.try_iter().flatten());
            text.len()
        };
        println!("{}", watched.describe(threads, bytes));
    }
    silence.ends(&mut patience, &watched);
    if let Some(warning) = silence.warning() {
        stuck::print_always(&warning);
    }
    let Controls {
        threads,
        output,
        mut text,
        ..
    } = controls;
    let ended = threads.end(TIMEOUT).unwrap();
    text.extend(output.try_iter().flatten());
    let (longest, place) = longest_silence;
    let before = String::from_utf8_lossy(&text[place.saturating_sub(60)..place]).into_owned();
    let text = String::from_utf8_lossy(&text).into_owned();
    println!(
        "{text}\nran for {:?}, and printed nothing for {longest:?} after {before:?}",
        start.elapsed()
    );
    if let Some(failure) = ended.failures.first() {
        panic!("{failure}\n{text}");
    }
    assert_eq!(ended.vcpus.len(), machine.vcpus as usize);
    (wait::join(control, TIMEOUT), text)
}

const COMMAND_LINE: &str = "console=ttyS0 panic=-1 reboot=t";
const LAST_LINE: &str = "TiVisor: timer works.\r\n";

#[test]
fn linux_runs_a_program_from_the_initramfs() {
    let initramfs = cpio("init", &elf(init()));
    let pci = Arc::new(PciAccess::default());
    let text = boot_until(SMALL, &initramfs, COMMAND_LINE, &pci, LAST_LINE);
    let has = |line: &str| assert!(text.contains(line), "no {line:?} in:\n{text}");

    let program = program_output(&text);
    assert!(program.contains("TiVisor: init started.\r\n"), "{text}");
    // The driver waited for the end of 100 writes, and each needed an interrupt. If it
    // had fallen back to polling, the count would be lower.
    let counts = program.lines().find(|l| l.ends_with("ttyS0"));
    let counts: Vec<_> = counts
        .expect("ttyS0 has an interrupt")
        .split_whitespace()
        .collect();
    let ["4:", count, "IO-APIC", "4-edge", "ttyS0"] = counts[..] else {
        panic!("{counts:?}");
    };
    assert!(count.parse::<u32>().unwrap() >= 100, "{count}");
    has("IOAPIC[0]: apic_id 0, version 17, address 0xfec00000, GSI 0-23");
    has(&format!("Kernel command line: {COMMAND_LINE}\r\n"));
    has("Hypervisor detected: KVM");
    has("kvm-clock: Using msrs 4b564d01 and 4b564d00");
    has("TSC deadline timer available");
    has("x86/PAT: Configuration [0-7]: WB");
    // Linux 6.9 changed these lines.
    let has_either = |a: &str, b: &str| {
        let found = text.contains(a) || text.contains(b);
        assert!(found, "neither {a:?} nor {b:?} in:\n{text}");
    };
    has_either(
        "Allowing 1 CPUs, 0 hotplug CPUs",
        "Allowing 1 present CPUs plus 0 hotplug CPUs",
    );
    has_either(
        "Max logical packages: 1\r\n",
        "Max. logical packages:   1\r\n",
    );
    for range in [
        "0000000000000000-0x000000000009ffff] usable",
        "00000000000a0000-0x00000000000fffff] reserved",
        "0000000000100000-0x000000000fffffff] usable",
        "00000000e0000000-0x00000000efffffff] reserved",
    ] {
        has(&format!("BIOS-e820: [mem 0x{range}"));
    }
    has("PCI: Using configuration type 1 for base access");
    has("[mem 0xe0000000-0xefffffff] has been reserved");
    finds_the_pci_devices(&text);
    assert!(pci.ports.load(Ordering::Relaxed) > 0);
    // Linux uses MMCONFIG for the registers after 0xFF.
    assert!(pci.mmconfig.load(Ordering::Relaxed) > 0);
    has_no_problems(&text);
}

fn finds_the_pci_devices(text: &str) {
    for line in [
        "for domain 0000 [bus 00-ff]",
        "PCI: Using host bridge windows from ACPI",
        "ACPI: PCI Root Bridge [PCI0] (domain 0000 [bus 00-ff])",
        "pci_bus 0000:00: root bus resource [io  0x1000-0xffff window]",
        "pci_bus 0000:00: root bus resource [mem 0xc0000000-0xdfffffff window]",
        "pci_bus 0000:00: root bus resource [bus 00-ff]",
        "pci 0000:00:00.0: [8086:29c0] type 00 class 0x060000",
        "pci 0000:00:05.0: [1234:5678] type 00 class 0xff0000",
    ] {
        assert!(text.contains(line), "no {line:?} in:\n{text}");
    }
    let count = text.lines().filter(|l| l.contains("] type 0")).count();
    assert_eq!(count, 3, "no other functions in:\n{text}");
}

#[test]
fn linux_uses_every_kind_of_bar() {
    let initramfs = cpio("init", &elf(bar_init()));
    let pci = Arc::new(PciAccess::default());
    let end = "TiVisor: BARs work.\r\n";
    let text = boot_until(SMALL, &initramfs, COMMAND_LINE, &pci, end);
    let host = Host::open().unwrap();
    let window = AddressMap::direct_boot(256 * MIB, host.guest_address_bits().unwrap());
    let window = window.unwrap().regions().last().unwrap().range;
    let start = window.start();
    let has = |line: &str| assert!(text.contains(line), "no {line:?} in:\n{text}");
    has(&format!(
        "root bus resource [mem {window_first:#x}-{:#x} window]",
        window.end() - 1,
        window_first = start
    ));
    // Linux keeps the addresses that the VMM chose.
    for (register, bar, resource) in [
        (0x10, 0, "[mem 0xc0000000-0xc0000fff]".to_owned()),
        (0x14, 1, "[io  0x1000-0x100f]".to_owned()),
        (
            0x18,
            2,
            format!("[mem {start:#x}-{:#x} 64bit pref]", start + 0xffff),
        ),
    ] {
        // Linux 6.9 changed this line.
        let old = format!("pci 0000:00:05.0: reg {register:#x}: {resource}");
        let new = format!("pci 0000:00:05.0: BAR {bar} {resource}");
        assert!(
            text.contains(&old) || text.contains(&new),
            "no {old:?} in:\n{text}"
        );
    }
    has("[mem 0xfd00000000-0xffffffffff] has been reserved");
    for problem in [
        "can't claim",
        "no compatible bridge window",
        "failed to assign",
    ] {
        assert!(!text.contains(problem), "{problem:?} in:\n{text}");
    }
    let device = pci.device.get().unwrap();
    assert_eq!(device.content(0, 8), 0x3232_3232);
    assert_eq!(device.content(1, 8), 0x1010_1010);
    assert_eq!(device.content(2, 8), 0x6464_6464);
    // Linux looks for the sizes while the BARs are off, so only enabling the device is a
    // change.
    assert_eq!(pci.updates.load(Ordering::Relaxed), 1);
}

#[test]
fn linux_uses_msix() {
    let initramfs = cpio("init", &elf(msix_init()));
    let pci = Arc::new(PciAccess {
        with_serial: true,
        ..PciAccess::default()
    });
    let machine = Machine { vcpus: 4, ..SMALL };
    let end = "TiVisor: MSI-X works.";
    let text = boot_until(machine, &initramfs, COMMAND_LINE, &pci, end);
    let has = |line: &str| assert!(text.contains(line), "no {line:?} in:\n{text}");
    has("0000:00:07.0: ttyS4 at I/O 0x1020 (irq = 24,");
    has_no_problems(&text);
    // At least one line for each move, and nothing else.
    let device = pci.serial.get().unwrap();
    let output = String::from_utf8(device.output()).unwrap();
    let lines = output.matches("MSI-X works\r\n").count();
    assert!(lines >= 400, "{lines}");
    assert!(output == "MSI-X works\r\n".repeat(lines), "{output:?}");
    assert_eq!(device.msix.lost_messages(), 0);

    let program = program_output(&text);
    let counts = program
        .lines()
        .find(|l| l.ends_with("ttyS4") && l.contains("24:"));
    let counts = counts.expect("ttyS4 has an interrupt").split_whitespace();
    let counts: Vec<_> = counts.collect();
    let [
        "24:",
        ref counts @ ..,
        "PCI-MSIX-0000:00:07.0",
        "0-edge",
        "ttyS4",
    ] = counts[..]
    else {
        panic!("{counts:?}");
    };
    // The program moved the interrupt to each CPU 100 times, and waited until it arrived there.
    let counts: Vec<u32> = counts.iter().map(|c| c.parse().unwrap()).collect();
    assert_eq!(counts.len(), 4);
    assert!(counts.iter().all(|&count| count >= 100), "{counts:?}");

    // Linux has enabled MSI-X with four vectors, and masked its vector at the end.
    assert_eq!(device.message_control(), 0x8003);
    let vectors = device.msix.vectors();
    assert!(vectors.iter().all(|v| v.masked && !v.pending));
    println!("{lines} lines, {counts:?}");
}

#[test]
fn linux_finds_the_pci_devices_with_mmconfig_alone() {
    let initramfs = cpio("init", &elf(init()));
    let pci = Arc::new(PciAccess {
        hide_ports: true,
        ..PciAccess::default()
    });
    let text = boot_until(SMALL, &initramfs, COMMAND_LINE, &pci, LAST_LINE);
    assert!(!text.contains("PCI: Using configuration type 1"), "{text}");
    finds_the_pci_devices(&text);
}

#[test]
fn linux_receives_the_power_button_twice_and_turns_the_power_off() {
    power_button(1, COMMAND_LINE);
}

/// In xAPIC mode, Linux gives the SCI, which is level-triggered, a logical destination.
#[test]
fn linux_receives_the_power_button_at_a_logical_destination() {
    let text = power_button(
        4,
        &format!("{COMMAND_LINE} nox2apic apic=debug ignore_loglevel"),
    );
    let entry = text.lines().rfind(|l| l.contains(" pin09, "));
    let entry = entry.expect("Linux prints the entries of the IOAPIC");
    assert!(
        entry.contains("level") && entry.contains("logical"),
        "{entry}"
    );
}

fn power_button(vcpus: u32, command_line: &str) -> String {
    let initramfs = cpio("init", &elf(power_init()));
    let pci = Arc::new(PciAccess::default());
    let machine = Machine { vcpus, ..SMALL };
    let mut presses = 0;
    let (end, text) = run(machine, &initramfs, command_line, &pci, |text, controls| {
        let ready = text.contains("TiVisor: ready.\r\n");
        // The second press only comes after the program has seen the first.
        let seen = text.matches("TiVisor: pressed.\r\n").count();
        if ready && presses < 2 && presses == seen {
            controls.power.press_power_button();
            presses += 1;
        }
        false
    });
    assert_eq!(end, ControlEnd::PoweredOff, "{text}");
    let program = program_output(&text);
    assert_eq!(program.matches("TiVisor: pressed.").count(), 2, "{text}");
    let sci = program
        .lines()
        .find(|l| l.ends_with(" acpi") && l.contains("IO-APIC"));
    let sci: Vec<_> = sci.expect("the SCI").split_whitespace().collect();
    let (counts, rest) = sci[1..].split_at(vcpus as usize);
    let count: u32 = counts.iter().map(|c| c.parse::<u32>().unwrap()).sum();
    assert_eq!(sci[0], "9:");
    // On another vCPU, the serial port can have the same vector. KVM then reports its EOI
    // too, and the SCI is sent once more while the guest has not handled it (S-I3).
    let most = if vcpus == 1 { 2 } else { 4 };
    assert!((2..=most).contains(&count), "{count}");
    assert_eq!(rest, ["IO-APIC", "9-fasteoi", "acpi"]);
    assert!(text.contains("ACPI: PM: (supports S0 S5)"), "{text}");
    text
}

const FIRST_ID: GenerationId = GenerationId::from_bytes([1; 16]);

/// The next step is only done when Linux has shown everything that the last ones cause, so the
/// speed of the host does not matter.
#[test]
fn linux_notices_every_new_generation_id() {
    /// Linux prints this when it has a new seed for its random numbers for this reason.
    const RESEEDED: &str = "random: crng reseeded due to virtual machine fork";
    const CHANGES: usize = 100;
    const TOGETHER: usize = 20;

    let module = generation_id_module();
    let init = elf(generation_init());
    let initramfs = cpio_files(&[("init", &init), ("vmgenid.ko.zst", &module)]);
    let pci = Arc::new(PciAccess::default());
    let machine = Machine { vcpus: 2, ..SMALL };
    let (mut changes, mut presses) = (0, 0);
    let mut id = FIRST_ID.to_bytes();
    // The kernel prints its messages at any time, so they are counted in the whole output.
    let mut seen = (0, 0);
    let (end, text) = run(machine, &initramfs, COMMAND_LINE, &pci, |_, controls| {
        // This can be more than `run` has passed, and it does not call this again for that.
        controls.receive_output();
        let all = String::from_utf8_lossy(&controls.text);
        let count = |line: &str| all.matches(&format!("{line}\r\n")).count();
        let program = program_output(&all);
        seen = (count(RESEEDED), program.matches("pressed.\r\n").count());
        let is_ready = program.contains("TiVisor: ready.\r\n");
        if !is_ready || seen.0 < changes || seen.1 < presses {
            return false;
        }
        assert_eq!(seen, (changes, presses), "{all}");
        if changes == CHANGES + TOGETHER {
            return true;
        }
        // Linux can still look at the value because of a notification without a change. With
        // only one other byte, it cannot see a mixture of both values, which would count as
        // another change.
        id[changes % id.len()] += 1;
        let new = GenerationId::from_bytes(id);
        if changes < CHANGES {
            if changes % 10 == 0 {
                // Nothing of this is a change. If Linux reacted, the count would be too high
                // in one of the next steps.
                vmgenid::notify(&controls.power);
                controls.threads.pause(TIMEOUT).unwrap();
                controls.threads.resume(TIMEOUT).unwrap();
            }
            vmgenid::change(&controls.vm, &controls.power, new).unwrap();
        } else {
            // Both have happened before the guest can see one of them.
            controls.threads.pause(TIMEOUT).unwrap();
            if changes % 2 == 0 {
                controls.power.press_power_button();
            }
            vmgenid::change(&controls.vm, &controls.power, new).unwrap();
            if changes % 2 == 1 {
                controls.power.press_power_button();
            }
            controls.threads.resume(TIMEOUT).unwrap();
            presses += 1;
        }
        changes += 1;
        false
    });
    assert_eq!(end, ControlEnd::Unused, "{text}");
    assert_eq!(seen, (CHANGES + TOGETHER, TOGETHER), "{text}");
    assert_eq!(text.matches(RESEEDED).count(), CHANGES + TOGETHER);
    has_no_problems(&text);
}

#[test]
fn linux_reads_and_sets_the_clock() {
    let now = || {
        let time = SystemTime::now().duration_since(UNIX_EPOCH);
        time.unwrap().as_secs()
    };
    let initramfs = cpio("init", &elf(clock_init()));
    let end = "TiVisor: clock set.\r\n";
    let start = now();
    let text = boot_until(SMALL, &initramfs, COMMAND_LINE, &Arc::default(), end);
    let while_running = start..=now();

    let number = |text: &str| {
        text.parse::<u64>()
            .unwrap_or_else(|e| panic!("{e}: {text}"))
    };
    // The kernel sets its own clock to this time.
    let line = text.lines().find(|l| l.contains("setting system clock to"));
    let line = line.unwrap_or_else(|| panic!("no system time in:\n{text}"));
    let seconds = line.split(['(', ')']).nth(1).unwrap();
    assert!(while_running.contains(&number(seconds)), "{line}");

    let program = program_output(&text);
    let clock = program
        .lines()
        .filter_map(|l| l.strip_prefix("TiVisor: clock "));
    let clock: Vec<_> = clock.filter(|l| *l != "set.").map(number).collect();
    let [first, second] = clock[..] else {
        panic!("{clock:?} in:\n{text}");
    };
    assert!(while_running.contains(&first), "{first}");
    // Setting it starts a second whose first half is already over, so 0.7 s later it is
    // 2100-03-01 00:00:00. A slow host can need longer.
    let new_day = 4_107_542_400;
    assert!((new_day..new_day + 5).contains(&second), "{second}");

    let has = |line: &str| assert!(text.contains(line), "no {line:?} in:\n{text}");
    has("registered as rtc0");
    has("no alarms, y3k, 114 bytes nvram");
    for problem in ["ACPI Error", "ACPI Warning", "WARNING:", "Unable to read"] {
        assert!(!text.contains(problem), "{problem:?} in:\n{text}");
    }
}

#[test]
fn linux_uses_the_pm_timer_as_its_clock() {
    let initramfs = cpio("init", &elf(pm_timer_init()));
    let clock = Arc::new(ClockCheck::default());
    let pci = Arc::new(PciAccess {
        clock: Some(Arc::clone(&clock)),
        ..PciAccess::default()
    });
    let end = "TiVisor: clock compared.\r\n";
    let text = boot_until(SMALL, &initramfs, COMMAND_LINE, &pci, end);
    for line in [
        "ACPI: PM-Timer IO Port: 0x608\r\n",
        "clocksource: acpi_pm: mask: 0xffffff ",
        "clocksource: Switched to clocksource acpi_pm\r\n",
    ] {
        assert!(text.contains(line), "no {line:?} in:\n{text}");
    }
    for problem in [
        "ACPI Error",
        "ACPI Warning",
        "WARNING:",
        "Marking clocksource",
    ] {
        assert!(!text.contains(problem), "{problem:?} in:\n{text}");
    }

    let samples = clock.0.lock().unwrap();
    // How much the guest gained on the host. Each reading of the timer can be up to one
    // tick, 280 ns, behind the exact time, and Linux converts ticks to nanoseconds with
    // an error below 1 in 10^9. Together that is less than 1 us.
    const TOLERANCE: i128 = 1000;
    let (first, second) = (samples.first, samples.second);
    let gain = second.min - first.max..=second.max - first.min;
    println!(
        "the guest gained {gain:?} ns in {} ns",
        samples.last - samples.start.unwrap()
    );
    assert!(
        *gain.start() <= TOLERANCE && *gain.end() >= -TOLERANCE,
        "{first:?}, {second:?}"
    );
}

#[test]
fn linux_finds_a_large_initramfs_next_to_the_kernel_limit() {
    // RAM ends above the highest address that the kernel allows for an initramfs, and
    // continues above 4 GiB.
    let mut initramfs = cpio("init", &elf(init()));
    initramfs.resize(64 << 20, 0);
    let machine = Machine {
        ram: 4096 * MIB,
        ..SMALL
    };
    let pci = Arc::new(PciAccess::default());
    let text = boot_until(machine, &initramfs, COMMAND_LINE, &pci, LAST_LINE);
    for line in [
        "RAMDISK: [mem 0x7c000000-0x7fffffff]",
        "0000000100000000-0x000000013fffffff] usable",
    ] {
        assert!(text.contains(line), "no {line:?} in:\n{text}");
    }
}

// Prints some files, runs on each CPU, and prints a dot for each. Then it keeps all CPUs
// partly busy, and prints lines.
machine_code!(
    smp_init,
    "sub rsp, 4096",
    "lea r12, [rip + 20f]", // directory, type
    "mov ebx, 2",
    "10: mov eax, 83", // mkdir
    "mov rdi, r12",
    "xor esi, esi",
    "syscall", // may exist
    "mov rsi, r12",
    "call 5f",
    "mov rdi, r12", // the type
    "mov eax, 165", // mount
    "mov rdx, r12",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "call 4f",
    "call 5f",
    "dec ebx",
    "jnz 10b",
    // Print the path and the content of each file.
    "11: cmp byte ptr [r12], 0",
    "je 12f",
    "mov eax, 2", // open
    "mov rdi, r12",
    "xor esi, esi",
    "call 4f",
    "mov ebx, eax",
    "mov rsi, r12",
    "call 5f",
    "lea rdx, [r12 - 1]",
    "sub rdx, rsi",
    "call 2f",
    "lea rsi, [rip + 25f]",
    "mov edx, 1",
    "call 2f",
    "xor eax, eax", // read
    "mov edi, ebx",
    "mov rsi, rsp",
    "mov edx, 4096",
    "call 4f",
    "mov edx, eax",
    "mov rsi, rsp",
    "call 2f",
    "jmp 11b",
    // Move to each CPU.
    "12: xor ebx, ebx",
    "13: mov rdi, rsp",
    "mov ecx, 128",
    "xor eax, eax",
    "rep stosb",
    "bts dword ptr [rsp], ebx",
    "mov eax, 203", // sched_setaffinity
    "xor edi, edi",
    "mov esi, 128",
    "mov rdx, rsp",
    "syscall",
    "cmp eax, -22", // no such CPU
    "je 14f",
    "call 6f",
    "mov eax, 309", // getcpu
    "mov rdi, rsp",
    "xor esi, esi",
    "xor edx, edx",
    "call 4f",
    "mov eax, -200",
    "cmp [rsp], ebx",
    "jne 6f",
    "lea rsi, [rip + 21f]",
    "mov edx, 1",
    "call 2f",
    "mov eax, 57", // fork
    "call 4f",
    "test eax, eax",
    "jz 15f",
    "inc ebx",
    "jmp 13b",
    "14: lea rsi, [rip + 22f]",
    "mov edx, 21",
    "call 2f",
    "16: lea rsi, [rip + 24f]",
    "mov edx, 5",
    "call 2f",
    "call 7f",
    "jmp 16b",
    // The work of a child: sleep and compute.
    "15: call 7f",
    "mov ecx, 100000",
    "17: dec ecx",
    "jnz 17b",
    "jmp 15b",
    // Sleeps for a millisecond.
    "7: mov eax, 35", // nanosleep
    "lea rdi, [rip + 23f]",
    "xor esi, esi",
    "jmp 4f",
    // Moves `r12` behind the string that begins there.
    "5: inc r12",
    "cmp byte ptr [r12 - 1], 0",
    "jne 5b",
    "ret",
    // Writes `edx` bytes at `rsi` to the console.
    "2: mov eax, 1",
    "xor edi, edi",
    // Makes a system call and ends the program if it fails.
    "4: syscall",
    "6: test eax, eax",
    "js 9f",
    "ret",
    "9: neg eax",
    "mov edi, eax",
    "mov eax, 60", // exit
    "syscall",
    ".balign 8",
    "23: .quad 0, 1000000",
    "25: .ascii \" \"",
    "21: .ascii \".\"",
    "22: .ascii \"\\nTiVisor: SMP works.\\n\"",
    "24: .ascii \"tick\\n\"",
    "20: .asciz \"/proc\"",
    ".asciz \"proc\"",
    ".asciz \"/sys\"",
    ".asciz \"sysfs\"",
    ".asciz \"/proc/cpuinfo\"", // its first 4 KiB, which end anywhere
    ".asciz \"/sys/devices/system/cpu/online\"",
    ".asciz \"/sys/devices/system/cpu/cpu1/topology/package_cpus_list\"",
    ".asciz \"/sys/devices/system/cpu/cpu1/topology/core_cpus_list\"",
    ".asciz \"/sys/devices/system/cpu/cpu1/topology/core_id\"",
    ".asciz \"/sys/devices/system/cpu/cpu1/cache/index0/shared_cpu_list\"",
    ".asciz \"/sys/devices/system/cpu/cpu1/cache/index2/shared_cpu_list\"",
    ".asciz \"/sys/devices/system/cpu/cpu1/cache/index3/shared_cpu_list\"",
    ".asciz \"/sys/devices/system/clocksource/clocksource0/current_clocksource\"",
    ".byte 0",
);

const SMP_WORKS: &str = "\r\nTiVisor: SMP works.\r\n";

/// How many CPUs `smp_init` has used. It prints a line with a dot for each.
fn cpus_used(program: &str) -> Option<usize> {
    let (before, _) = program.split_once(SMP_WORKS)?;
    let dots = before.lines().last()?;
    dots.bytes().all(|b| b == b'.').then_some(dots.len())
}

#[test]
fn every_missing_cpu_is_noticed() {
    let output = |cpus| format!("/sys/x 1\r\n{}{SMP_WORKS}tick\r\n", ".".repeat(cpus));
    let message = "[    9.876543] hrtimer: interrupt took ... ns\r\n";
    for cpus in [254, 255] {
        let program = output(cpus);
        for place in 0..=program.len() {
            let (before, after) = program.split_at(place);
            let text = [before, message, after].concat();
            assert_eq!(cpus_used(&program_output(&text)), Some(cpus), "{text}");
        }
    }
    assert_eq!(cpus_used("...x...\r\nTiVisor: SMP works.\r\n"), None);
    assert_eq!(cpus_used("....\r\n"), None);
}

/// The guest does not see features whose state TiVisor does not save.
fn hides_unsaved_features(program: &str) {
    let mut lines = program.lines().filter_map(|line| line.split_once(':'));
    let flags = lines.find(|(name, _)| name.trim() == "flags");
    let (_, flags) = flags.unwrap_or_else(|| panic!("no flags in:\n{program}"));
    let flags: Vec<_> = flags.split_whitespace().collect();
    assert!(flags.contains(&"hypervisor"), "{flags:?}");
    for hidden in [
        "vmx",
        "svm",
        "user_shstk",
        "ibt",
        "pdcm",
        "arch_lbr",
        "sgx",
        "sev",
    ] {
        assert!(!flags.contains(&hidden), "{hidden} in {flags:?}");
    }
}

/// The output of `smp_init` on a machine with all of its CPUs.
fn all_cpus_work(vcpus: u32, text: &str) {
    let program = program_output(text);
    let all = format!("0-{}", vcpus - 1);
    for (file, content) in [
        ("cpu/online", all.as_str()),
        ("cpu/cpu1/topology/package_cpus_list", &all),
        ("cpu/cpu1/topology/core_cpus_list", "1"),
        ("cpu/cpu1/topology/core_id", "1"),
        ("cpu/cpu1/cache/index0/shared_cpu_list", "1"),
        ("cpu/cpu1/cache/index2/shared_cpu_list", "1"),
        ("cpu/cpu1/cache/index3/shared_cpu_list", &all),
        ("clocksource/clocksource0/current_clocksource", "tsc"),
    ] {
        let line = format!("/sys/devices/system/{file} {content}\r\n");
        assert!(program.contains(&line), "no {line:?} in:\n{text}");
    }
    hides_unsaved_features(&program);
    let used = cpus_used(&program);
    assert_eq!(used, Some(vcpus as usize), "not all CPUs in:\n{text}");
    has_no_problems(text);
}

fn boots_with(vcpus: u32, command_line: &str) -> String {
    let initramfs = cpio("init", &elf(smp_init()));
    let pci = Arc::new(PciAccess::default());
    let ram = 256 * MIB + u64::from(vcpus) * 16 * MIB;
    let machine = Machine { ram, vcpus };
    let text = boot_until(machine, &initramfs, command_line, &pci, SMP_WORKS);
    all_cpus_work(vcpus, &text);
    text
}

#[test]
fn linux_uses_2_vcpus() {
    boots_with(2, COMMAND_LINE);
}

#[test]
fn linux_uses_4_vcpus() {
    boots_with(4, COMMAND_LINE);
}

/// More than 8 vCPUs, and a number that leaves gaps at the end of the APIC IDs.
#[test]
fn linux_uses_9_vcpus_in_xapic_mode() {
    boots_with(9, &format!("{COMMAND_LINE} nox2apic"));
}

/// The programs of `smp_init` sleep, compute and print all the time.
#[test]
fn linux_continues_after_every_pause() {
    const PAUSES: usize = 2_000;
    let initramfs = cpio("init", &elf(smp_init()));
    let pci = Arc::new(PciAccess::default());
    let machine = Machine { vcpus: 4, ..SMALL };
    let mut pauses = 0;
    let mut longest = Duration::ZERO;
    // How many ticks the guest had printed when the last pause began.
    let mut ticks = 0;
    let mut went_on = false;
    let (end, text) = run(machine, &initramfs, COMMAND_LINE, &pci, |text, controls| {
        // While the kernel boots and while the programs run, also if much output arrives at
        // once. After the last pause, the guest has to go on.
        let count = |text: &str| text.matches("tick\r\n").count();
        if pauses < PAUSES || ticks < 20 {
            for i in 1..=10 {
                let start = Instant::now();
                controls.threads.pause(TIMEOUT).unwrap();
                longest = longest.max(start.elapsed());
                if i == 10 {
                    // Nothing follows during the pause, so later ticks are from after it.
                    ticks = count(&controls.program_output());
                }
                controls.threads.resume(TIMEOUT).unwrap();
                pauses += 1;
            }
            return false;
        }
        went_on = count(text) >= ticks + 20;
        went_on
    });
    assert_eq!(end, ControlEnd::Unused);
    println!("{pauses} pauses, the longest took {longest:?}");
    // The text is no proof: if nothing more arrives, `run` pauses and resumes the guest to
    // describe it, and that could end a pause that should have ended before.
    assert!(went_on, "{text}");
    all_cpus_work(4, &text);
}

/// KVM must keep every state that a real guest can have, because a restore fails if it
/// does not (S-L2).
#[test]
fn every_state_of_linux_can_be_restored() {
    const STATES: usize = 200;
    let initramfs = cpio("init", &elf(smp_init()));
    let pci = Arc::new(PciAccess::default());
    let machine = Machine { vcpus: 4, ..SMALL };
    let host = Host::open().unwrap();
    let map = AddressMap::direct_boot(machine.ram, host.guest_address_bits().unwrap()).unwrap();
    let mut count = 0;
    let (end, text) = run(machine, &initramfs, COMMAND_LINE, &pci, |text, controls| {
        for _ in 0..5 {
            let paused = controls.threads.pause(TIMEOUT).unwrap();
            // The host can be too busy, but not every time.
            let mut attempts = (0..100).map(|_| {
                let vcpus = paused.on_each(|v| v.clock().unwrap()).unwrap();
                let clocks = controls.vm.clocks(vcpus);
                if let Err(ClockError::Imprecise { .. }) = clocks {
                    std::thread::sleep(Duration::from_millis(1));
                }
                clocks
            });
            let clocks = attempts.find(|c| !matches!(c, Err(ClockError::Imprecise { .. })));
            let (clocks, moment) = clocks.expect("the clocks can be read").unwrap();
            let moment = Arc::new(moment);
            let same = Arc::clone(&moment);
            let states = paused.on_each(move |v| v.state_since(&same)).unwrap();
            let states: Vec<_> = states.into_iter().map(Result::unwrap).collect();
            let interrupts = controls.vm.interrupts().stop();
            let (ioapic, _) = interrupts.state(&moment, &states).unwrap();
            drop(interrupts);
            let (rtc, power) = (controls.rtc.state(), controls.power.state());
            let serial = controls.serial.state();
            controls.threads.resume(TIMEOUT).unwrap();
            let vm = VmBuilder::new(&host, &map, Topology::one_package(machine.vcpus));
            let new = vm.unwrap().build().create_vcpus_to_restore().unwrap();
            let states: Vec<_> = states.into_iter().map(|s| s.into_state()).collect();
            // The state can also be in a file, and the new VM gets it from there.
            let saved = SavedState {
                id: SavedId::random().unwrap(),
                machine: MachineVersion::DirectBoot1,
                contents: Contents {
                    vcpus: states,
                    clocks,
                    ioapic,
                    rtc,
                    power,
                    serial,
                    ..saved_state::contents(machine.vcpus, 1, machine.ram)
                },
            };
            let read = SavedState::from_bytes(&saved.to_bytes().unwrap()).unwrap();
            assert_eq!(read, saved);
            let Contents {
                vcpus: states,
                clocks,
                ..
            } = read.contents;
            let result = new.prepare(states.clone()).and_then(|prepared| {
                let timed = prepared.set_clocks(&clocks, Duration::ZERO);
                timed.unwrap().finish()
            });
            result.unwrap_or_else(|e| panic!("{e}: {states:#x?}"));
            count += 1;
        }
        // Until the programs run on all CPUs.
        count >= STATES && text.contains(SMP_WORKS)
    });
    assert_eq!(end, ControlEnd::Unused);
    assert!(count >= STATES, "only {count} states:\n{text}");
}

#[test]
fn linux_uses_the_largest_number_of_vcpus() {
    boots_with(255, COMMAND_LINE);
}

// Stands for a kernel. It sits at the 64-bit entry point and stores the state in which
// it was started at 0x8000.
machine_code!(
    report_state,
    "mov edi, 0x8000",
    "mov [rdi], rsi",
    "mov eax, cs",
    "mov [rdi + 8], eax",
    "mov eax, ds",
    "mov [rdi + 12], eax",
    "mov eax, es",
    "mov [rdi + 16], eax",
    "mov eax, ss",
    "mov [rdi + 20], eax",
    "fnstcw [rdi + 24]",
    "mov rax, cr4",
    "or eax, 0x200", // OSFXSR, which SSE instructions need
    "mov cr4, rax",
    "stmxcsr [rdi + 28]",
    "mov ecx, 0x2ff", // MTRR default type
    "rdmsr",
    "mov [rdi + 32], eax",
    "mov ecx, 0x1a0", // IA32_MISC_ENABLE
    "rdmsr",
    "mov [rdi + 36], eax",
    "mov ebx, 0xfee00000", // LAPIC
    "mov eax, [rbx + 0x350]",
    "mov [rdi + 40], eax",
    "mov eax, [rbx + 0x360]",
    "mov [rdi + 44], eax",
    // Load the segments again, which reads the GDT.
    "mov eax, 0x18",
    "mov ds, eax",
    "mov ss, eax",
    "mov esp, 0x9000",
    "pushfq",
    "pop rax",
    "mov [rdi + 48], rax",
    "push 0x10",
    "lea rax, [rip + 2f]",
    "push rax",
    "retfq",
    "2: out 0xf4, al",
);

/// Ends the guest at its first port write.
struct EndBus;

impl Bus for EndBus {
    fn port_read(&self, _: u16, _: &mut [u8]) -> Option<ConfigChange> {
        None
    }
    fn port_write(&self, _: u16, _: &[u8]) -> Option<ConfigChange> {
        Some(ConfigChange::Reset)
    }
    fn mmio_read(&self, _: u64, _: &mut [u8]) -> Option<ConfigChange> {
        None
    }
    fn mmio_write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

/// The real kernel with `code` at its 64-bit entry point.
fn kernel_with(code: &[u8]) -> Vec<u8> {
    let mut kernel = kernel();
    let entry = (usize::from(kernel[0x1f1]) + 1) * 512 + 0x200;
    kernel[entry..entry + code.len()].copy_from_slice(code);
    kernel
}

#[test]
fn kernel_starts_in_the_documented_state() {
    let host = Host::open().expect("these tests need a host that passes `tivisor check`");
    let map = AddressMap::direct_boot(256 * MIB, host.guest_address_bits().unwrap()).unwrap();
    let vm = VmBuilder::new(&host, &map, Topology::one_package(1))
        .unwrap()
        .build();
    let mut vcpus = vm.create_vcpus().unwrap();
    let source = LinuxBoot {
        kernel: &kernel_with(report_state()),
        initramfs: b"initramfs",
        command_line: b"some options",
        generation_id: Some(FIRST_ID),
    };
    linux::boot(&vm, &mut vcpus, &source).unwrap();
    // The control thread does not run, so the request of `EndBus` ends the guest.
    let (handle, _) = Control::new(DeviceBus::new(map).1);
    let stop = vcpus[0].run(&EndBus, &handle);
    assert_eq!(stop.unwrap_or_else(|e| panic!("{e}")), Stop::Terminated);

    let state = read::<56>(&vm, 0x8000);
    let at = |offset: usize| u32::from_le_bytes(state[offset..offset + 4].try_into().unwrap());
    assert_eq!([at(8), at(12), at(16), at(20)], [0x10, 0x18, 0x18, 0x18]);
    assert_eq!(at(24) & 0xffff, 0x37f, "x87 control word");
    assert_eq!(at(28), 0x1f80, "MXCSR");
    assert_eq!(at(32), 0x806, "MTRRs are enabled and write-back");
    assert_eq!(at(36) & 1, 1, "fast string operations");
    assert_eq!(at(40), 0x700, "LINT0 is ExtINT");
    assert_eq!(at(44), 0x400, "LINT1 is NMI");
    assert_eq!(at(48) & 0x200, 0, "interrupts are disabled");

    // RSI points to the zero page, which points to everything else.
    let zero_page = read::<4096>(&vm, at(0).into());
    let pointer = |offset: usize| {
        let bytes = zero_page[offset..offset + 4].try_into().unwrap();
        u64::from(u32::from_le_bytes(bytes))
    };
    assert_eq!(&read(&vm, pointer(0x218)), b"initramfs");
    assert_eq!(pointer(0x21c), 9);
    assert_eq!(&read(&vm, pointer(0x228)), b"some options\0");
    assert_eq!(&read(&vm, pointer(0x070)), b"RSD PTR ");
    // Linux only sees whether this changes, so this is the test for the first value.
    assert_eq!(read(&vm, 0xd_f010), FIRST_ID.to_bytes());
}

fn read<const N: usize>(vm: &Vm, address: u64) -> [u8; N] {
    let mut data = [0; N];
    vm.read_ram(address, &mut data).unwrap();
    data
}

// Accesses random places in and around configuration space in every width, 20000 times.
// Then stores the ID of the host bridge as both ways return it, and resets the VM.
machine_code!(
    random_accesses,
    "mov esp, 0x9000",
    "mov r8, 0x9e3779b97f4a7c15",
    "mov r9d, 20000",
    "2: mov rax, r8", // xorshift
    "shl rax, 13",
    "xor r8, rax",
    "mov rax, r8",
    "shr rax, 7",
    "xor r8, rax",
    "mov rax, r8",
    "shl rax, 17",
    "xor r8, rax",
    // MMCONFIG: anywhere, or near the host bridge. The offsets are not aligned, so
    // accesses cross registers, pages and the ends of the range.
    "mov ebx, r8d",
    "and ebx, 0xfffffff",
    "bt r8, 40",
    "jc 3f",
    "and ebx, 0x1fff",
    "3: mov eax, 0xdffffff8",
    "add rbx, rax",
    "mov al, [rbx]",
    "mov ax, [rbx]",
    "mov eax, [rbx]",
    "mov rax, [rbx]",
    "mov [rbx], r8b",
    "mov [rbx], r8w",
    "mov [rbx], r8d",
    "mov [rbx], r8",
    // Ports 0xCF0 to 0xD0F, except for the byte that resets the VM.
    "mov edx, r8d",
    "shr edx, 12",
    "and edx, 0x1f",
    "add edx, 0xcf0",
    "call 5f",
    // The data register with a valid address.
    "mov eax, r8d",
    "and eax, 0x1ffff",
    "or eax, 0x80000000",
    "mov edx, 0xcf8",
    "out dx, eax",
    "mov edx, r8d",
    "shr edx, 20",
    "and edx, 3",
    "add edx, 0xcfc",
    "call 5f",
    "dec r9d",
    "jnz 2b",
    // The accesses have changed the position of MMCONFIG. Set it as firmware does.
    "mov eax, 0x80000064",
    "xor ecx, ecx",
    "call 7f",
    "mov eax, 0x80000060",
    "mov ecx, 0xe0000001",
    "call 7f",
    "mov edi, 0x8000",
    "mov edx, 0xcf8",
    "mov eax, 0x80000000",
    "out dx, eax",
    "mov edx, 0xcfc",
    "in eax, dx",
    "mov [rdi], eax",
    "mov ebx, 0xe0000000",
    "mov eax, [rbx]",
    "mov [rdi + 4], eax",
    "mov edx, 0xcf9",
    "mov al, 6",
    "out dx, al",
    "mov dword ptr [rdi], 0", // must not run
    "ud2",
    // Reads and writes the port in `edx`.
    "5: in al, dx",
    "in ax, dx",
    "in eax, dx",
    "mov eax, r8d",
    "out dx, ax",
    "out dx, eax",
    "cmp edx, 0xcf9",
    "je 6f",
    "out dx, al",
    "6: ret",
    // Writes `ecx` to the register in `eax`.
    "7: mov edx, 0xcf8",
    "out dx, eax",
    "mov edx, 0xcfc",
    "mov eax, ecx",
    "out dx, eax",
    "ret",
);

#[test]
fn random_configuration_accesses_do_not_stop_the_vm() {
    let (end, ids) = stuck::run_or_fail(|| {
        let host = Host::open().expect("these tests need a host that passes `tivisor check`");
        let map = AddressMap::direct_boot(256 * MIB, host.guest_address_bits().unwrap()).unwrap();
        let vm = VmBuilder::new(&host, &map, Topology::one_package(1))
            .unwrap()
            .build();
        let mut vcpus = vm.create_vcpus().unwrap();
        let source = LinuxBoot {
            kernel: &kernel_with(random_accesses()),
            initramfs: &[],
            command_line: b"",
            generation_id: None,
        };
        linux::boot(&vm, &mut vcpus, &source).unwrap();
        let (bus, mut editor) = DeviceBus::new(map.clone());
        attach_pci(&map, &mut editor);
        let (handle, control) = Control::new(editor);
        let control = std::thread::spawn(move || control.run());
        let stop = vcpus[0].run(&bus, &handle);
        let end = End {
            vcpu: stop.unwrap_or_else(|e| panic!("{e}")),
            control: control.join().unwrap(),
        };
        (end, read::<8>(&vm, 0x8000))
    });
    let reset = End {
        vcpu: Stop::Terminated,
        control: ControlEnd::ResetRequested,
    };
    assert_eq!(end, reset);
    let id = [0x86, 0x80, 0xc0, 0x29];
    assert_eq!(ids, *[id, id].as_flattened());
}

// Executes the steps at `SCRIPT`, and then resets the VM. A step has a kind, an address
// and a value, which is written or replaced by what was read.
machine_code!(
    run_script,
    "mov esi, 0x8000000",
    "2: mov eax, [rsi]",
    "mov rdx, [rsi + 8]",
    "mov rbx, [rsi + 16]",
    "lea rsi, [rsi + 24]",
    "dec eax",
    "js 9f",
    "jz 3f",
    "dec eax",
    "jz 4f",
    "dec eax",
    "jz 5f",
    "dec eax",
    "jz 6f",
    "in eax, dx", // 5
    "mov [rsi - 8], eax",
    "jmp 2b",
    "3: mov ebx, [rdx]", // 1
    "mov [rsi - 8], ebx",
    "jmp 2b",
    "4: mov [rdx], ebx", // 2
    "jmp 2b",
    "5: mov eax, ebx", // 3
    "out dx, eax",
    "jmp 2b",
    "6: mov eax, ebx", // 4
    "out dx, al",
    "jmp 2b",
    "9: mov edx, 0xcf9",
    "mov al, 6",
    "out dx, al",
    "ud2",
);
const SCRIPT: u64 = 0x800_0000;

#[derive(Debug, Clone, Copy)]
enum Do {
    Read(u64),
    Write(u64, u32),
    PortWrite(u16, u32),
    PortWriteByte(u16, u8),
    PortRead(u16),
}

/// Writes a register of a PCI device.
fn configure(slot: u8, register: u8, value: u32) -> [Do; 2] {
    let address = 1 << 31 | u32::from(slot) << 11 | u32::from(register);
    [Do::PortWrite(0xcf8, address), Do::PortWrite(0xcfc, value)]
}

/// Start of the window for 64-bit BARs on this host.
fn high_window(map: &AddressMap) -> u64 {
    let mut windows = map.regions().filter(|r| r.kind == RegionKind::PciWindow);
    windows.nth(1).unwrap().range.start()
}

/// Lets a guest with two test devices execute the script, and returns the values of all
/// steps. `check` can look at the VM afterwards. The first 8 GiB of the window for
/// 64-bit BARs are mapped, at the same address.
fn execute(script: impl Fn(u64) -> Vec<Do>, check: impl FnOnce(&Vm) + Send + 'static) -> Vec<u32> {
    let host = Host::open().expect("these tests need a host that passes `tivisor check`");
    let bits = host.guest_address_bits().unwrap();
    let map = AddressMap::direct_boot(256 * MIB, bits).unwrap();
    let high = high_window(&map);
    let script = script(high);
    let (end, values) = stuck::run_or_fail(move || {
        let vm = VmBuilder::new(&host, &map, Topology::one_package(1))
            .unwrap()
            .build();
        let mut vcpus = vm.create_vcpus().unwrap();
        let source = LinuxBoot {
            kernel: &kernel_with(run_script()),
            initramfs: &[],
            command_line: b"",
            generation_id: None,
        };
        linux::boot(&vm, &mut vcpus, &source).unwrap();

        // Two more levels of page tables, and one page directory for each GiB.
        const PDPT: u64 = 0x2_0000;
        let entry = |table: u64, index: u64, value: u64| {
            let data = (value | 0b11).to_le_bytes();
            vm.write_ram(table + (index & 0x1ff) * 8, &data).unwrap();
        };
        let top = vcpus[0].registers().unwrap().special.cr3;
        let mut old = [0; 8];
        vm.read_ram(top + (high >> 39) * 8, &mut old).unwrap();
        // The first 512 GiB have a table already.
        let pdpt = match u64::from_le_bytes(old) & !0xfff {
            0 => PDPT,
            table => table,
        };
        entry(top, high >> 39, pdpt);
        for gib in 0..8 {
            let directory = PDPT + 0x1000 + gib * 0x1000;
            entry(pdpt, (high >> 30) + gib, directory);
            for page in 0..512 {
                let address = high + (gib << 30) + (page << 21);
                entry(directory, page, address | 1 << 7);
            }
        }

        let mut bytes = Vec::new();
        for step in &script {
            let (kind, address, value) = match *step {
                Do::Read(address) => (1, address, 0),
                Do::Write(address, value) => (2, address, value),
                Do::PortWrite(port, value) => (3, port.into(), value),
                Do::PortWriteByte(port, value) => (4, port.into(), value.into()),
                Do::PortRead(port) => (5, port.into(), 0),
            };
            for field in [kind, address, value.into()] {
                bytes.extend(field.to_le_bytes());
            }
        }
        let len = bytes.len();
        bytes.extend([0; 24]);
        vm.write_ram(SCRIPT, &bytes).unwrap();

        let (bus, mut editor) = DeviceBus::new(map.clone());
        vm.interrupts().attach(&mut editor).unwrap();
        attach_pci(&map, &mut editor);
        let (handle, control) = Control::new(editor);
        let control = std::thread::spawn(move || control.run());
        let stop = vcpus[0].run(&bus, &handle);
        let end = End {
            vcpu: stop.unwrap_or_else(|e| panic!("{e}")),
            control: control.join().unwrap(),
        };
        vm.read_ram(SCRIPT, &mut bytes[..len]).unwrap();
        check(&vm);
        let values = bytes[..len].chunks(24).map(|step| {
            let value = step[16..20].try_into().unwrap();
            u32::from_le_bytes(value)
        });
        (end, values.collect())
    });
    let reset = End {
        vcpu: Stop::Terminated,
        control: ControlEnd::ResetRequested,
    };
    assert_eq!(end, reset);
    values
}

const COMMAND: u8 = 0x04;
const BAR0: u8 = 0x10;
const BAR2: u8 = 0x18;
const LOW: u32 = 0xc000_0000;
const NOTHING: u32 = u32::MAX;

/// Executes steps, some of which must read a certain value.
fn expect(script: impl Fn(u64) -> Vec<(Do, Option<u32>)>) {
    let steps = std::sync::Mutex::new(Vec::new());
    let values = execute(
        |high| {
            let script = script(high);
            *steps.lock().unwrap() = script.clone();
            script.iter().map(|(step, _)| *step).collect()
        },
        |_| {},
    );
    for (n, ((step, expected), value)) in steps.lock().unwrap().iter().zip(values).enumerate() {
        if let Some(expected) = expected {
            assert_eq!(value, *expected, "step {n}: {step:x?}");
        }
    }
}

/// Collects steps for [`expect`].
#[derive(Default)]
struct Steps(Vec<(Do, Option<u32>)>);

impl Steps {
    fn set(&mut self, slot: u8, register: u8, value: u32) {
        let steps = configure(slot, register, value);
        self.0.extend(steps.map(|step| (step, None)));
    }

    fn read(&mut self, address: u64, expected: u32) {
        self.0.push((Do::Read(address), Some(expected)));
    }

    fn write(&mut self, address: u64, value: u32) {
        self.0.push((Do::Write(address, value), None));
    }
}

#[test]
fn a_guest_swaps_bars() {
    expect(|high| {
        let mut steps = Steps::default();
        for slot in [5, 6] {
            steps.set(slot, COMMAND, 0b011);
        }
        steps.0.push((Do::PortRead(0x1000), Some(5)));
        steps.0.push((Do::PortRead(0x1010), Some(6)));
        // First 32-bit BARs, and then 64-bit ones, of which only the lower half changes.
        for (register, flags, a, size) in [
            (BAR0, 0, u64::from(LOW), 0x1000),
            (BAR2, 0b1100, high, 0x1_0000),
        ] {
            let b = a + size;
            let set = |steps: &mut Steps, slot, address: u64| {
                steps.set(slot, register, address as u32 | flags);
            };
            steps.read(a, 5);
            steps.read(b, 6);
            steps.write(a + 4, 0x5555);
            steps.write(b + 4, 0x6666);
            // Both are at `b`, and the one that was there before responds.
            set(&mut steps, 5, b);
            steps.read(a, NOTHING);
            steps.read(b, 6);
            set(&mut steps, 6, a);
            for (address, id, content) in [(a, 6, 0x6666), (b, 5, 0x5555)] {
                steps.read(address, id);
                steps.read(address + 4, content);
                steps.write(address + 8, content + 1);
                steps.read(address + 8, content + 1);
            }
        }
        steps.0
    });
}

#[test]
fn a_guest_moves_a_bar_in_parts() {
    const GIB: u64 = 1 << 30;
    expect(|high| {
        let mut steps = Steps::default();
        steps.set(5, COMMAND, 0b010);
        // Only the upper half, and then only the lower half.
        let upper = (high >> 32) as u32;
        steps.set(5, BAR2 + 4, upper + 1);
        steps.read(high, NOTHING);
        steps.read(high + 4 * GIB, 5);
        steps.set(5, BAR2, 0x4000_0000);
        steps.read(high + 4 * GIB, NOTHING);
        steps.read(high + 5 * GIB, 5);
        // Out of the window and back.
        steps.set(5, BAR2 + 4, 0);
        steps.read(high + 5 * GIB, NOTHING);
        steps.read(0x4000_0000, NOTHING);
        steps.set(5, BAR2 + 4, upper);
        steps.read(high + GIB, 5);

        // One byte in the middle of the register.
        steps.0.push((configure(5, BAR0, 0)[0], None));
        steps.0.push((Do::PortWriteByte(0xcfe, 0x12), None));
        steps.read(LOW.into(), NOTHING);
        steps.read(0xc012_0000, 5);
        // A size check of an enabled BAR hides it for a moment.
        steps.set(5, BAR0, NOTHING);
        steps.0.push((Do::PortRead(0xcfc), Some(0xffff_f000)));
        steps.read(0xc012_0000, NOTHING);
        steps.set(5, BAR0, 0xc012_0000);
        steps.read(0xc012_0000, 5);
        steps.set(5, COMMAND, 0);
        steps.read(0xc012_0000, NOTHING);
        steps.read(high + GIB, NOTHING);
        // The address can change while the BAR is off.
        steps.set(5, BAR0, 0xc034_0000);
        steps.read(0xc034_0000, NOTHING);
        steps.set(5, COMMAND, 0b010);
        steps.read(0xc034_0000, 5);
        steps.read(high + GIB, 5);
        steps.0
    });
}

#[test]
fn a_guest_turns_mmconfig_off_and_on() {
    const PCIEXBAR: u8 = 0x60;
    const ID: u32 = 0x29c0_8086;
    expect(|_| {
        let mut steps = Steps::default();
        steps.read(0xe000_0000, ID);
        for (value, expected) in [
            (0, NOTHING),
            (0xe000_0001, ID),
            (0xb000_0001, NOTHING),
            (0xe000_0001, ID),
        ] {
            steps.set(0, PCIEXBAR, value);
            steps.read(0xe000_0000, expected);
            // The ports work in any case.
            steps.0.push((Do::PortWrite(0xcf8, 0x8000_0000), None));
            steps.0.push((Do::PortRead(0xcfc), Some(ID)));
        }
        // Through MMCONFIG itself.
        steps.write(0xe000_0060, 0);
        steps.read(0xe000_0000, NOTHING);
        steps.0
    });
}

/// Moves BARs to addresses that are allowed or not, and looks after each change at all
/// of these addresses.
#[test]
fn random_bar_addresses_do_no_harm() {
    const RAM: u64 = 0x900_0000;
    const IOAPIC: u64 = 0xfec0_0000;
    const LAPIC_VERSION: u64 = 0xfee0_0030;
    const PATTERN: u32 = 0x5a5a_0000;
    const CHANGES: usize = 3000;
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random = move |limit: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % limit
    };
    let choices: Vec<_> = (0..CHANGES)
        .map(|_| {
            (
                5 + random(2) as u8,
                random(8),
                random(12) as usize,
                random(1 << 32) as u32,
            )
        })
        .collect();

    let places = |high: u64| {
        let window = u64::from(LOW);
        [
            RAM,
            window,
            window + 0x1000,
            window + 0xf000,
            window + 0x1_0000,
            0xdfff_f000,
            0xe002_8000, // the registers of slot 5
            IOAPIC,
            0xfee0_0000,
            0xffff_0000,
            high,
            high + 0x1_0000,
        ]
    };
    /// What the registers of a device say: whether the BARs are on, and their addresses.
    #[derive(Clone, Copy)]
    struct Registers {
        on: bool,
        bars: [(u64, u64); 2],
    }
    let probes = std::sync::Mutex::new(Vec::new());
    let values = execute(
        |high| {
            let places = places(high);
            let mut registers = [0x1000, 0x1_0000].map(|_| Registers {
                on: false,
                bars: [(0, 0x1000), (0, 0x1_0000)],
            });
            for (i, device) in registers.iter_mut().enumerate() {
                device.bars[0].0 = u64::from(LOW) + 0x1000 * i as u64;
                device.bars[1].0 = high + 0x1_0000 * i as u64;
            }
            let mut script = vec![Do::Write(RAM, PATTERN), Do::Write(RAM + 0xfffc, PATTERN)];
            let mut probes = probes.lock().unwrap();
            for &(slot, action, place, noise) in &choices {
                let device = &mut registers[usize::from(slot) - 5];
                let place = places[place];
                match action {
                    0 => {
                        device.on = !device.on;
                        let command = u32::from(device.on) << 1 | noise & 0b101;
                        script.extend(configure(slot, COMMAND, command));
                    }
                    1 => {
                        // One half of the 64-bit BAR.
                        let (address, _) = &mut device.bars[1];
                        let half = noise & 1;
                        let part = if half == 0 {
                            place as u32 & !0xffff
                        } else {
                            (place >> 32) as u32
                        };
                        let shift = 32 * half;
                        *address = *address & !(0xffff_ffff << shift) | u64::from(part) << shift;
                        script.extend(configure(slot, BAR2 + 4 * half as u8, part));
                    }
                    2 | 3 => {
                        device.bars[1].0 = place & !0xffff;
                        script.extend(configure(slot, BAR2, place as u32));
                        script.extend(configure(slot, BAR2 + 4, (place >> 32) as u32));
                    }
                    _ => {
                        device.bars[0].0 = u64::from(place as u32);
                        script.extend(configure(slot, BAR0, place as u32));
                    }
                }
                for place in places {
                    // Which devices may respond here: those with a BAR in a window.
                    let in_window = |start: u64, size: u64| {
                        let low = (LOW.into()..0xe000_0000).contains(&start);
                        (low && start + size <= 0xe000_0000) || start >= high
                    };
                    let mut ids = Vec::new();
                    for (id, device) in (5u32..).zip(&registers) {
                        for (start, size) in device.bars {
                            let here = (start..start + size).contains(&place);
                            if device.on && here && in_window(start, size) {
                                let offset = place - start;
                                ids.push(if offset == 0 { id } else { 0 });
                            }
                        }
                    }
                    probes.push((script.len(), place, ids));
                    script.push(Do::Read(place));
                }
                script.push(Do::Read(LAPIC_VERSION));
                script.push(Do::Read(RAM + 0xfffc));
            }
            script
        },
        |vm| {
            let content = read::<0x1_0000>(vm, RAM);
            let pattern = PATTERN.to_le_bytes();
            assert_eq!(
                (&content[..4], &content[0xfffc..]),
                (&pattern[..], &pattern[..])
            );
            assert!(content[4..0xfffc].iter().all(|b| *b == 0));
        },
    );

    let probes = probes.into_inner().unwrap();
    let mut seen = [0; 3];
    for (index, place, ids) in &probes {
        let value = values[*index];
        let context = || format!("step {index}: {value:#x} at {place:#x}, possible {ids:?}");
        match *place {
            RAM => assert_eq!(value, PATTERN, "{}", context()),
            // The selected register, which nothing changes.
            IOAPIC => assert_eq!(value, 0, "{}", context()),
            0xe002_8000 => assert_eq!(value, 0x5678_1234, "{}", context()),
            // The APIC ID.
            0xfee0_0000 => assert_eq!(value, 0, "{}", context()),
            _ => match &ids[..] {
                [] => assert_eq!(value, NOTHING, "{}", context()),
                [id] if value != NOTHING => assert_eq!(value, *id, "{}", context()),
                // Another BAR can overlap a part of it that is not at this place.
                [_] => seen[2] += 1,
                ids => assert!(ids.contains(&value) || value == NOTHING, "{}", context()),
            },
        }
        seen[usize::from(ids.len() > 1)] += usize::from(!ids.is_empty());
    }
    let lapic: Vec<_> = probes
        .chunks(12)
        .map(|probes| values[probes[11].0 + 1])
        .collect();
    assert!(lapic.iter().all(|v| *v == lapic[0] && *v != NOTHING));
    println!(
        "one BAR {}, several {}, hidden {}",
        seen[0], seen[1], seen[2]
    );
    assert!(seen[0] > 1000 && seen[1] > 100, "{seen:?} is too tame");
    assert!(seen[2] < seen[0] / 5, "{seen:?}: BARs are missing");
}
