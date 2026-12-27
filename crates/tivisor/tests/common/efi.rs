//! EFI programs, and disks from which firmware starts them.

#![allow(dead_code, reason = "no test file uses everything")]

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

const SECTOR: usize = 512;

/// Creates the file of a disk with a FAT file system. It contains `program` where firmware looks for
/// a boot loader, `\EFI\BOOT\BOOTX64.EFI`, and `others` in the root directory. Their names must have
/// at most 8 capital letters.
pub fn create_disk(path: &Path, program: &[u8], others: &[(&str, &[u8])]) {
    /// FAT16 with one table, 512 entries in the root directory and clusters of 4 KiB.
    const SECTORS: usize = 128 << 11;
    const CLUSTER: usize = 8 * SECTOR;
    const TABLE: usize = 1;
    const ROOT: usize = TABLE + 128;
    const DATA: usize = ROOT + 32;
    const END: u16 = 0xffff;

    let disk = File::create_new(path).unwrap();
    disk.set_len((SECTORS * SECTOR) as u64).unwrap();
    let write = |sector: usize, data: &[u8]| {
        disk.write_all_at(data, (sector * SECTOR) as u64).unwrap();
    };

    let mut boot = [0; SECTOR];
    for (offset, data) in [
        (0, &[0xeb, 0x3c, 0x90][..]),
        (3, b"TIVISOR "),
        (11, &(SECTOR as u16).to_le_bytes()),
        (13, &[(CLUSTER / SECTOR) as u8]),
        (14, &(TABLE as u16).to_le_bytes()),
        (16, &[1]),                                   // tables
        (17, &512u16.to_le_bytes()),                  // entries of the root directory
        (21, &[0xf8]),                                // a hard disk
        (22, &((ROOT - TABLE) as u16).to_le_bytes()), // sectors of the table
        (32, &(SECTORS as u32).to_le_bytes()),
        (38, &[0x29]), // the next fields exist
        (43, b"TIVISOR    FAT16   "),
        (510, &[0x55, 0xaa]),
    ] {
        boot[offset..offset + data.len()].copy_from_slice(data);
    }
    write(0, &boot);

    let entry = |name: &[u8; 11], attributes: u8, cluster: u16, len: usize| {
        let mut entry = [0; 32];
        entry[..11].copy_from_slice(name);
        entry[11] = attributes;
        entry[24..26].copy_from_slice(&0x5c21u16.to_le_bytes()); // a valid date
        entry[26..28].copy_from_slice(&cluster.to_le_bytes());
        entry[28..].copy_from_slice(&(len as u32).to_le_bytes());
        entry
    };
    let directory = |name, cluster| entry(name, 0x10, cluster, 0);
    // The first two entries are not for clusters. The directories have the clusters 2 and 3.
    let mut table = vec![0xfff8, END, END, END];
    let mut add = |name: &[u8; 11], data: &[u8]| {
        let first = table.len();
        let count = data.len().div_ceil(CLUSTER);
        table.extend((1..count).map(|i| (first + i) as u16).chain([END]));
        assert!(DATA + table.len() * (CLUSTER / SECTOR) <= SECTORS);
        write(DATA + (first - 2) * (CLUSTER / SECTOR), data);
        entry(name, 0x20, first as u16, data.len())
    };
    let program = add(b"BOOTX64 EFI", program);
    let mut root = vec![directory(b"EFI        ", 2)];
    for (name, data) in others {
        let name = format!("{name:11}").into_bytes().try_into().unwrap();
        root.push(add(&name, data));
    }
    write(ROOT, root.as_flattened());
    for (cluster, parent, content) in [(2, 0, directory(b"BOOT       ", 3)), (3, 2, program)] {
        let entries = [
            directory(b".          ", cluster),
            directory(b"..         ", parent),
            content,
        ];
        let sector = DATA + usize::from(cluster - 2) * (CLUSTER / SECTOR);
        write(sector, entries.as_flattened());
    }
    let table: Vec<_> = table.iter().flat_map(|entry| entry.to_le_bytes()).collect();
    write(TABLE, &table);
}

/// An EFI application that consists of `code`. It can be at any address.
fn application(code: &[u8]) -> Vec<u8> {
    const HEADERS: usize = 0x200;
    const SECTION: usize = 0x1000;
    let raw = code.len().next_multiple_of(HEADERS);
    let mut image = vec![0; HEADERS + raw];
    let number = |value: usize| (value as u32).to_le_bytes();
    for (offset, data) in [
        (0, &b"MZ"[..]),
        (0x3c, &number(0x40)), // where the real header is
        (0x40, b"PE\0\0"),
        (0x44, &0x8664u16.to_le_bytes()), // x86-64
        (0x46, &[1]),                     // sections
        (0x54, &240u16.to_le_bytes()),    // size of the optional header
        (0x56, &0x22u16.to_le_bytes()),   // executable, any address
        // The optional header.
        (0x58, &0x20bu16.to_le_bytes()),
        (0x5c, &number(raw)),     // code
        (0x68, &number(SECTION)), // entry point
        (0x6c, &number(SECTION)), // code
        (0x78, &number(SECTION)), // alignment in memory
        (0x7c, &number(HEADERS)), // alignment in the file
        (
            0x90,
            &number(SECTION + code.len().next_multiple_of(SECTION)),
        ),
        (0x94, &number(HEADERS)),
        (0x9c, &[10]), // an EFI application
        (0xc4, &[16]), // directories, which are all empty
        // The section.
        (0x148, b".text"),
        (0x150, &number(code.len())),
        (0x154, &number(SECTION)),
        (0x158, &number(raw)),
        (0x15c, &number(HEADERS)),
        (0x16c, &0xe000_0020u32.to_le_bytes()), // code that can be read and written
        (HEADERS, code),
    ] {
        image[offset..offset + data.len()].copy_from_slice(data);
    }
    image
}

machine_code!(
    fail_to_boot,
    "mov dx, 0x3f8",
    "lea rcx, [rip + 3f]",
    "1: mov al, [rcx]",
    "test al, al",
    "jz 2f",
    "out dx, al",
    "inc rcx",
    "jmp 1b",
    "2: movabs rax, 0x800000000000000e", // EFI_NOT_FOUND
    "ret",
    "3:",
);

/// Prints this text and returns an error, so that the firmware tries the next disk.
pub fn boot_loader_that_fails(text: &str) -> Vec<u8> {
    application(&[fail_to_boot(), text.as_bytes(), &[0]].concat())
}

// Checks that a variable does not exist, writes it, reads it, and resets the machine. All variables
// have the attributes that make them permanent.
machine_code!(
    write_variable,
    "sub rsp, 0x38",
    "mov rbx, [rdx + 88]", // the runtime services
    "xor r12d, r12d",
    "1: mov qword ptr [rsp + 40], 8",
    "mov qword ptr [rsp + 48], 0",
    "lea rcx, [rip + 20f]",
    "lea rdx, [rip + 21f]",
    "xor r8d, r8d",
    "lea r9, [rsp + 40]",
    "lea rax, [rsp + 48]",
    "mov [rsp + 32], rax",
    "call [rbx + 72]", // GetVariable
    "test r12d, r12d",
    "jnz 2f",
    "mov cl, 'p'",
    "movabs rdx, 0x800000000000000e", // EFI_NOT_FOUND
    "cmp rax, rdx",
    "jne 9f",
    "inc r12d",
    "lea rcx, [rip + 20f]",
    "lea rdx, [rip + 21f]",
    "mov r8d, 7", // non-volatile, for the firmware and for the operating system
    "mov r9d, 8",
    "lea rax, [rip + 22f]",
    "mov [rsp + 32], rax",
    "call [rbx + 88]", // SetVariable
    "mov cl, 's'",
    "test rax, rax",
    "jnz 9f",
    "jmp 1b",
    "2: mov cl, 'g'",
    "test rax, rax",
    "jnz 9f",
    "mov rax, [rsp + 48]",
    "cmp rax, [rip + 22f]",
    "jne 9f",
    "lea rsi, [rip + 23f]",
    "mov ecx, 9",
    "mov edx, 0x3f8",
    "rep outsb",
    "xor ecx, ecx", // a cold reset
    "xor edx, edx",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "call [rbx + 104]", // ResetSystem
    "mov cl, 'r'",
    // Prints the letter of what has failed.
    "9: mov edx, 0x3f8",
    "mov al, '!'",
    "out dx, al",
    "mov al, cl",
    "out dx, al",
    "8: pause",
    "jmp 8b",
    "20: .short 'T', 'e', 's', 't', 0",
    "21: .long 0x5469566d",
    ".short 0x7325, 0x4c1e",
    ".byte 0x9a, 0x31, 0x5b, 0x0c, 0x62, 0xe7, 0x84, 0x1d",
    "22: .ascii \"TiVisor.\"",
    "23: .ascii \"\\nwritten\\n\"",
);

/// Writes a variable that did not exist, prints [`WRITTEN`] and resets the machine. If anything is
/// different, it prints `!` and a letter, and stops: `p` if the variable existed.
pub fn variable_writer() -> Vec<u8> {
    application(write_variable())
}

pub const WRITTEN: &str = "\nwritten\n";

// Checks that a variable does not exist and writes it. Then it reads it again after each byte from
// the serial port. The interrupts are off while it waits, because the firmware would take the byte.
machine_code!(
    keep_variable,
    "sub rsp, 0x38",
    "mov rbx, [rdx + 88]", // the runtime services
    "call 5f",
    "mov cl, 'p'",
    "movabs rdx, 0x800000000000000e", // EFI_NOT_FOUND
    "cmp rax, rdx",
    "jne 9f",
    "lea rcx, [rip + 20f]",
    "lea rdx, [rip + 21f]",
    "mov r8d, 7", // non-volatile, for the firmware and for the operating system
    "mov r9d, 8",
    "lea rax, [rip + 22f]",
    "mov [rsp + 32], rax",
    "call [rbx + 88]", // SetVariable
    "mov cl, 's'",
    "test rax, rax",
    "jnz 9f",
    "cli",
    "lea rsi, [rip + 23f]",
    "mov ecx, 9",
    "1: mov edx, 0x3f8",
    "rep outsb",
    "2: mov edx, 0x3fd",
    "in al, dx",
    "test al, 1",
    "jnz 3f",
    "pause",
    "jmp 2b",
    "3: mov edx, 0x3f8",
    "in al, dx",
    "sti",
    "call 5f",
    "cli",
    "mov cl, 'g'",
    "test rax, rax",
    "jnz 9f",
    "mov rax, [rsp + 48]",
    "cmp rax, [rip + 22f]",
    "jne 9f",
    "lea rsi, [rip + 24f]",
    "mov ecx, 6",
    "jmp 1b",
    // Prints the letter of what has failed.
    "9: mov edx, 0x3f8",
    "mov al, '!'",
    "out dx, al",
    "mov al, cl",
    "out dx, al",
    "8: pause",
    "jmp 8b",
    // Reads the variable. The addresses are 8 higher than those of the caller, and the call needs a
    // stack of its own that is aligned.
    "5: sub rsp, 0x38",
    "mov qword ptr [rsp + 0x40 + 40], 8",
    "mov qword ptr [rsp + 0x40 + 48], 0",
    "lea rcx, [rip + 20f]",
    "lea rdx, [rip + 21f]",
    "xor r8d, r8d",
    "lea r9, [rsp + 0x40 + 40]",
    "lea rax, [rsp + 0x40 + 48]",
    "mov [rsp + 32], rax",
    "call [rbx + 72]", // GetVariable
    "add rsp, 0x38",
    "ret",
    "20: .short 'T', 'e', 's', 't', 0",
    "21: .long 0x5469566d",
    ".short 0x7325, 0x4c1e",
    ".byte 0x9a, 0x31, 0x5b, 0x0c, 0x62, 0xe7, 0x84, 0x1d",
    "22: .ascii \"TiVisor.\"",
    "23: .ascii \"\\nwritten\\n\"",
    "24: .ascii \"\\nkept\\n\"",
);

/// Writes a variable that did not exist, and prints [`WRITTEN`]. After each byte from the serial
/// port, it reads the variable, and prints [`KEPT`] if it has the same value. If anything is
/// different, it does as [`variable_writer`].
pub fn variable_keeper() -> Vec<u8> {
    application(keep_variable())
}

pub const KEPT: &str = "\nkept\n";

// Loads the kernel from the disk of this program, gives it the command line, and starts it.
machine_code!(
    load_linux,
    "sub rsp, 0x68",
    "mov r12, rcx",
    "mov rbx, [rdx + 96]", // the boot services
    "lea rdx, [rip + 21f]",
    "lea r8, [rsp + 64]",
    "call [rbx + 152]", // HandleProtocol: what the firmware knows about this program
    "test rax, rax",
    "jnz 9f",
    "mov rcx, [rsp + 64]",
    "mov rcx, [rcx + 24]", // the disk
    "lea rdx, [rip + 22f]",
    "lea r8, [rsp + 72]",
    "call [rbx + 152]", // HandleProtocol: its file system
    "test rax, rax",
    "jnz 9f",
    "mov rcx, [rsp + 72]",
    "lea rdx, [rsp + 80]",
    "call [rcx + 8]", // OpenVolume
    "test rax, rax",
    "jnz 9f",
    "mov rcx, [rsp + 80]",
    "lea rdx, [rsp + 88]",
    "lea r8, [rip + 20f]",
    "mov r9d, 1",
    "mov qword ptr [rsp + 32], 0",
    "call [rcx + 8]", // Open, only for reading
    "test rax, rax",
    "jnz 9f",
    "mov ecx, 2",
    "mov rdx, [rip + 23f]",
    "lea r8, [rsp + 72]",
    "call [rbx + 64]", // AllocatePool
    "test rax, rax",
    "jnz 9f",
    "mov r13, [rsp + 72]",
    "mov rax, [rip + 23f]",
    "mov [rsp + 96], rax",
    "mov rcx, [rsp + 88]",
    "lea rdx, [rsp + 96]",
    "mov r8, r13",
    "call [rcx + 32]", // Read
    "test rax, rax",
    "jnz 9f",
    "xor ecx, ecx",
    "mov rdx, r12",
    "xor r8d, r8d",
    "mov r9, r13",
    "mov rax, [rsp + 96]",
    "mov [rsp + 32], rax",
    "lea rax, [rsp + 72]",
    "mov [rsp + 40], rax",
    "call [rbx + 200]", // LoadImage, from the memory
    "test rax, rax",
    "jnz 9f",
    "mov r13, [rsp + 72]",
    "mov rcx, r13",
    "lea rdx, [rip + 21f]",
    "lea r8, [rsp + 80]",
    "call [rbx + 152]", // HandleProtocol: what the firmware knows about the kernel
    "test rax, rax",
    "jnz 9f",
    "mov rax, [rsp + 80]",
    "mov rcx, [rsp + 64]",
    "mov rcx, [rcx + 24]",
    "mov [rax + 24], rcx", // the disk with the initramfs
    "mov ecx, [rip + 23f + 8]",
    "mov [rax + 48], ecx",
    "lea rcx, [rip + 23f + 12]",
    "mov [rax + 56], rcx",
    "mov rcx, r13",
    "xor edx, edx",
    "xor r8d, r8d",
    "call [rbx + 208]", // StartImage
    "9: mov edx, 0x3f8",
    "mov al, '!'",
    "out dx, al",
    "8: pause",
    "jmp 8b",
    "20: .short 'L', 'I', 'N', 'U', 'X', 0",
    "21: .long 0x5b1b31a1",
    ".short 0x9562, 0x11d2",
    ".byte 0x8e, 0x3f, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b",
    "22: .long 0x964e5b22",
    ".short 0x6459, 0x11d2",
    ".byte 0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b",
    // The size of the kernel follows, and the command line with its size.
    "23:",
);

/// Creates a disk from which this kernel boots. It is the kernel itself that reads the initramfs.
pub fn create_linux_disk(path: &Path, kernel: &[u8], initramfs: &[u8], command_line: &str) {
    let line = format!("{command_line} initrd=\\INITRD\0");
    let line: Vec<_> = line.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let sizes = [
        &(kernel.len() as u64).to_le_bytes()[..],
        &(line.len() as u32).to_le_bytes(),
    ];
    let program = application(&[load_linux(), &sizes.concat(), &line].concat());
    create_disk(path, &program, &[("LINUX", kernel), ("INITRD", initramfs)]);
}
