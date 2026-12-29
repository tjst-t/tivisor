//! The test kernel and programs for it.

#![allow(dead_code, reason = "no test file uses everything")]

use std::io::Write;
use std::path::{Path, PathBuf};

/// The fetched kernel, or the one that `TIVISOR_TEST_KERNEL` names. Other versions can
/// boot and still fail a test, because they word some messages differently.
pub fn kernel() -> Vec<u8> {
    fetched("TIVISOR_TEST_KERNEL", "vmlinuz")
}

/// The driver for virtio-rng, which is a module of that kernel. `TIVISOR_TEST_VIRTIO_RNG`
/// can name another one.
pub fn virtio_rng_module() -> Vec<u8> {
    fetched("TIVISOR_TEST_VIRTIO_RNG", "virtio-rng.ko.zst")
}

/// The driver for the VM Generation ID, which is a module of that kernel.
/// `TIVISOR_TEST_VMGENID` can name another one.
pub fn generation_id_module() -> Vec<u8> {
    fetched("TIVISOR_TEST_VMGENID", "vmgenid.ko.zst")
}

fn fetched(variable: &str, name: &str) -> Vec<u8> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp/test-kernel");
    let path = std::env::var_os(variable).map_or(directory.join(name), PathBuf::from);
    std::fs::read(&path).unwrap_or_else(|e| {
        panic!(
            "cannot read {}: {e}\nRun scripts/fetch-test-kernel.sh first.",
            path.display()
        )
    })
}

/// A bzImage that contains nothing but `code`, which begins in 64-bit mode.
pub fn bzimage(code: &[u8]) -> Vec<u8> {
    const SECTOR: usize = 512;
    let size = (0x200 + code.len()).max(0x1000).next_multiple_of(16);
    let mut image = vec![0; 3 * SECTOR + size];
    for (offset, data) in [
        (0x1f1, &[2][..]),                          // sectors before the kernel, minus one
        (0x1f4, &(size as u32 / 16).to_le_bytes()), // size in units of 16 bytes
        (0x1fe, &[0x55, 0xaa]),                     // boot flag
        (0x201, &[0x6a]),                           // length of the header
        (0x202, b"HdrS"),                           // magic
        (0x206, &0x020fu16.to_le_bytes()),          // version
        (0x211, &[1]),                              // loaded at 1 MiB or higher
        (0x22c, &0x7fff_ffffu32.to_le_bytes()),     // highest address of an initramfs
        (0x230, &0x20_0000u32.to_le_bytes()),       // alignment
        (0x234, &[1]),                              // relocatable
        (0x236, &1u16.to_le_bytes()),               // has a 64-bit entry point
        (0x238, &2047u32.to_le_bytes()),            // longest command line
        (0x258, &(16u64 << 20).to_le_bytes()),      // address
        (0x260, &(size as u32).to_le_bytes()),      // memory that it needs
        (3 * SECTOR + 0x200, code),                 // the entry point
    ] {
        image[offset..offset + data.len()].copy_from_slice(data);
    }
    image
}

/// A static ELF executable that consists of `code`.
pub fn elf(code: &[u8]) -> Vec<u8> {
    const BASE: u64 = 0x40_0000;
    const HEADERS: u64 = 64 + 56;
    let mut file = Vec::new();
    let mut put = |bytes: &[u8]| file.extend_from_slice(bytes);
    // ELF header: 64-bit, little endian, version 1, EXEC, x86-64.
    put(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0");
    put(&2u16.to_le_bytes());
    put(&62u16.to_le_bytes());
    put(&1u32.to_le_bytes());
    put(&(BASE + HEADERS).to_le_bytes()); // entry
    put(&64u64.to_le_bytes()); // offset of the program header
    put(&0u64.to_le_bytes()); // no section headers
    put(&0u32.to_le_bytes());
    for size in [64u16, 56, 1, 0, 0, 0] {
        put(&size.to_le_bytes());
    }
    // Program header: LOAD the whole file, readable and executable.
    put(&1u32.to_le_bytes());
    put(&5u32.to_le_bytes());
    let size = HEADERS + code.len() as u64;
    for value in [0, BASE, BASE, size, size, 0x1000] {
        put(&value.to_le_bytes());
    }
    put(code);
    file
}

/// A cpio archive in the `newc` format with one executable file.
pub fn cpio(name: &str, content: &[u8]) -> Vec<u8> {
    cpio_files(&[(name, content)])
}

/// A cpio archive in the `newc` format with executable files.
pub fn cpio_files(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut archive = Vec::new();
    let files = files.iter().map(|&(name, file)| (name, 0o100_755, file));
    for (name, mode, content) in files.chain([("TRAILER!!!", 0, &[][..])]) {
        archive.extend(b"070701");
        let name_size = name.len() + 1;
        for value in [1, mode, 0, 0, 1, 0, content.len(), 0, 0, 0, 0, name_size, 0] {
            write!(archive, "{value:08X}").unwrap();
        }
        archive.extend(name.as_bytes());
        archive.push(0);
        archive.resize(archive.len().next_multiple_of(4), 0);
        archive.extend(content);
        archive.resize(archive.len().next_multiple_of(4), 0);
    }
    archive
}

machine_code!(
    restart,
    "mov edx, 0x602",
    "mov eax, 0x100",
    "out dx, ax",
    "lea rsi, [rip + 5f]",
    "mov ecx, 6",
    "mov edx, 0x3f8",
    "rep outsb",
    "3: pause",
    "mov edx, 0x600",
    "in ax, dx",
    "test ax, 0x100",
    "jz 3b",
    "mov al, 0xfe",
    "out 0x64, al",
    "4: hlt",
    "jmp 4b",
    "5: .ascii \"ready\\n\"",
);

/// A kernel that enables the power button, prints, and restarts when the button is pressed.
pub fn restart_on_button() -> Vec<u8> {
    bzimage(restart())
}

// Checks that all CPUs work, by running on each of them, and restarts the machine.
machine_code!(
    reboot_init,
    "sub rsp, 128",
    "xor ebx, ebx",
    "1: mov rdi, rsp",
    "mov ecx, 128",
    "xor eax, eax",
    "rep stosb",
    "bts dword ptr [rsp], ebx",
    "mov eax, 203", // sched_setaffinity
    "xor edi, edi",
    "mov esi, 128",
    "mov rdx, rsp",
    "syscall",
    "test eax, eax",
    "js 2f", // no such CPU
    "lea rsi, [rip + 5f]",
    "mov edx, 1",
    "call 3f",
    "inc ebx",
    "jmp 1b",
    "2: lea rsi, [rip + 6f]",
    "mov edx, 17",
    "call 3f",
    "mov eax, 16", // ioctl
    "mov edi, 1",
    "mov esi, 0x5409", // TCSBRK, with an argument that means tcdrain
    "mov edx, 1",
    "syscall",
    "mov eax, 169", // reboot
    "mov edi, 0xfee1dead",
    "mov esi, 672274793",
    "mov edx, 0x1234567", // LINUX_REBOOT_CMD_RESTART
    "syscall",
    "ud2",
    // Writes `edx` bytes at `rsi` to the console.
    "3: mov eax, 1",
    "mov edi, 1",
    "syscall",
    "ret",
    "5: .ascii \".\"",
    "6: .ascii \"\\nTiVisor: ready.\\n\"",
);

/// An initramfs whose program prints a dot for each CPU and [`READY`], and restarts.
pub fn reboot_initramfs() -> Vec<u8> {
    cpio("init", &elf(reboot_init()))
}

pub const READY: &str = "\r\nTiVisor: ready.\r\n";

// Enables the `TestDevice` in slot 5, checks the ID in each BAR, and writes to offset 8 of it.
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

/// An initramfs whose program uses all BARs of the `TestDevice` in slot 5, prints [`BARS_WORK`] and
/// waits. It has written [`BAR_VALUES`] to offset 8 of each BAR.
pub fn bar_initramfs() -> Vec<u8> {
    cpio("init", &elf(bar_init()))
}

pub const BARS_WORK: &str = "TiVisor: BARs work.\r\n";
pub const BAR_VALUES: [u32; 3] = [0x3232_3232, 0x1010_1010, 0x6464_6464];

/// What programs printed, without the messages of the kernel.
///
/// The kernel can print a message at any time, also in the middle of what a program
/// prints. It never interrupts a message, and each line of one begins with the time.
pub fn program_output(text: &str) -> String {
    /// Whether the text begins with a time such as `[    1.234567] `.
    fn begins_with_time(text: &str) -> bool {
        let time = text.strip_prefix('[').and_then(|t| t.split_once("] "));
        let Some((seconds, fraction)) = time.and_then(|(time, _)| time.split_once('.')) else {
            return false;
        };
        let is_number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        seconds.len() >= 5
            && is_number(seconds.trim_start_matches(' '))
            && fraction.len() == 6
            && is_number(fraction)
    }

    let mut output = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('[') {
        let (before, message) = rest.split_at(start);
        output += before;
        rest = if begins_with_time(message) {
            message.split_once('\n').map_or("", |(_, rest)| rest)
        } else {
            output.push('[');
            &message[1..]
        };
    }
    output + rest
}

/// Fails if a kernel that was started by UEFI firmware complains about something.
pub fn has_no_problems_with_firmware(text: &str) {
    // Linux does not know the I/O ports of the bridge, because the root has none below 0x1000. This
    // has no effect.
    let bridge = "pci 0000:00:1f.0: ";
    let lines = text.lines().filter(|line| !line.contains(bridge));
    has_no_problems(&lines.collect::<Vec<_>>().join("\n"));
}

/// Fails if the kernel complains about something.
pub fn has_no_problems(text: &str) {
    for problem in [
        "WARNING:",
        "BUG:",
        "Call Trace",
        "Firmware Bug",
        "Firmware Warn",
        "FW_BUG",
        "stall",
        "lockup",
        "not responding",
        "failed to come online",
        "CPU topo:  Boot",
        "TSC synchronization",
        "MTRR: Disabled",
        "mtrr: your CPUs",
        "Disabled fast string",
        "Marking TSC unstable",
        "Marking clocksource",
        "APIC timer disabled",
        "MADT or MP tables are not detected",
        "nobody cared",
        "No irq handler",
        "ACPI Error",
        "ACPI Warning",
        "ACPI BIOS",
        "ACPI Exception",
        "ACPI: Unable",
        "AcpiEnable",
        "PCI: Fatal",
        "PCI: not using",
        // It says this about the E820 map too, which is normal on machines since 2023.
        "PCI: Ignoring host bridge windows",
        "conflict",
        "can't claim",
    ] {
        assert!(!text.contains(problem), "{problem:?} in:\n{text}");
    }
}

// Changes a UEFI variable with efivarfs, one step per start, and restarts: creates it, replaces the
// value, deletes it, and so on.
machine_code!(
    variable_init,
    "mov eax, 83", // mkdir
    "lea rdi, [rip + 20f]",
    "mov esi, 0x1ff",
    "call 4f",
    "mov eax, 165", // mount
    "lea rdi, [rip + 21f]",
    "lea rsi, [rip + 20f]",
    "mov rdx, rdi",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "call 4f",
    "sub rsp, 64",
    "mov eax, 2", // open
    "lea rdi, [rip + 22f]",
    "xor esi, esi",
    "syscall",
    "cmp eax, -2", // ENOENT
    "je 1f",
    "test eax, eax",
    "js 9f",
    "mov ebx, eax",
    "call 5f",
    "cmp eax, 8",
    "je 2f",
    // The second value, so it is deleted.
    "mov r12d, 203",
    "cmp eax, 9",
    "jne 10f",
    "lea rsi, [rip + 24f]",
    "call 6f",
    "call 7f",
    "mov eax, 87", // unlink
    "lea rdi, [rip + 22f]",
    "call 4f",
    "mov eax, 2",
    "lea rdi, [rip + 22f]",
    "xor esi, esi",
    "syscall",
    "mov r12d, 204",
    "cmp eax, -2",
    "jne 10f",
    "lea rsi, [rip + 32f]",
    "jmp 8f",
    // There is none.
    "1: mov esi, 0x41", // O_WRONLY | O_CREAT
    "lea r13, [rip + 23f]",
    "mov r14d, 8",
    "call 3f",
    "lea rsi, [rip + 30f]",
    "jmp 8f",
    // The first value, so it is replaced.
    "2: lea rsi, [rip + 23f]",
    "call 6f",
    "call 7f",
    "mov esi, 1",
    "lea r13, [rip + 24f]",
    "mov r14d, 9",
    "call 3f",
    "lea rsi, [rip + 31f]",
    // Prints the 20 bytes at `rsi` and restarts.
    "8: mov eax, 1",
    "mov edi, 1",
    "mov edx, 20",
    "syscall",
    "mov eax, 16",
    "mov edi, 1",
    "mov esi, 0x5409",
    "mov edx, 1",
    "syscall",
    "mov eax, 169",
    "mov edi, 0xfee1dead",
    "mov esi, 672274793",
    "mov edx, 0x1234567",
    "syscall",
    "ud2",
    // Opens the variable with the flags `esi`, writes `r14d` bytes at `r13`, and closes it.
    "3: mov eax, 2",
    "lea rdi, [rip + 22f]",
    "mov edx, 0x1a4",
    "call 4f",
    "mov ebx, eax",
    "mov eax, 1",
    "mov edi, ebx",
    "mov rsi, r13",
    "mov edx, r14d",
    "call 4f",
    "mov r12d, 205",
    "cmp eax, r14d",
    "jne 10f",
    "mov eax, 3",
    "mov edi, ebx",
    "jmp 4f",
    // Reads the file `ebx` to the stack of the caller.
    "5: xor eax, eax",
    "mov edi, ebx",
    "lea rsi, [rsp + 8]",
    "mov edx, 64",
    "jmp 4f",
    // Compares the `eax` bytes there with those at `rsi`.
    "6: mov ecx, eax",
    "lea rdi, [rsp + 8]",
    "mov r12d, 206",
    "repe cmpsb",
    "jne 10f",
    "ret",
    // Allows changes: the kernel protects variables that it does not know.
    "7: push 0",
    "mov eax, 16", // ioctl
    "mov edi, ebx",
    "mov esi, 0x40086602", // FS_IOC_SETFLAGS
    "mov rdx, rsp",
    "call 4f",
    "pop rax",
    "ret",
    // Makes a system call and ends the program if it fails.
    "4: syscall",
    "test rax, rax",
    "js 9f",
    "ret",
    "9: neg eax",
    "mov r12d, eax",
    "10: mov edi, r12d",
    "mov eax, 60", // exit
    "syscall",
    "20: .asciz \"/v\"",
    "21: .asciz \"efivarfs\"",
    "22: .asciz \"/v/TiVisorTest-5f0c1a52-6f0e-4b55-9d2f-3a1c7be0d344\"",
    "23: .byte 7, 0, 0, 0, 1, 2, 3, 4",
    "24: .byte 7, 0, 0, 0, 5, 6, 7, 8, 9",
    "30: .ascii \"TiVisor: is new.   \\n\"",
    "31: .ascii \"TiVisor: replaced. \\n\"",
    "32: .ascii \"TiVisor: deleted.  \\n\"",
);

/// An initramfs whose program creates, replaces or deletes a UEFI variable, tells that with one of
/// [`VARIABLE_STEPS`], and restarts. The next step comes after the next start.
pub fn variable_initramfs() -> Vec<u8> {
    cpio("init", &elf(variable_init()))
}

pub const VARIABLE_STEPS: [&str; 3] = [
    "TiVisor: is new.",
    "TiVisor: replaced.",
    "TiVisor: deleted.",
];
