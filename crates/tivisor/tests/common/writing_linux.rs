//! Linux with four processes that write to a disk all the time, and check what they have written.

#![allow(dead_code, reason = "no test file uses everything")]

use std::fs;
use std::path::Path;

use super::boot;
use super::busy_linux::VCPUS;

/// Each process has as many blocks of 4 KiB for itself.
pub const BLOCKS: usize = 64;
const BLOCK: usize = 4096;
pub const SIZE: usize = VCPUS as usize * BLOCKS * BLOCK;
/// After so many writes, a process prints its letter.
pub const LETTER: u64 = 16;

// Four processes, each with its own blocks. Each writes the numbers from 1, one after another, to
// its next block, and reads the last block again. The first one has none before it: after a reset, the
// disk still has the numbers from before. Every eighth write is flushed. If a system call fails or a
// number is wrong, the process prints an `X` and stops.
machine_code!(
    writing_init,
    "sub rsp, 32768",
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
    "mov esi, 0x4002", // O_RDWR | O_DIRECT
    "call 4f",
    "mov r12d, eax",
    "mov ebx, 3",
    "2: mov eax, 57", // fork
    "call 4f",
    "test eax, eax",
    "jz 3f",
    "dec ebx",
    "jnz 2b",
    "3: lea r15, [rsp + 8192]",
    "and r15, -4096",
    "mov r14d, 1",
    "8: mov rdi, r15",
    "mov rax, r14",
    "mov ecx, 512",
    "rep stosq",
    "mov rcx, r14",
    "call 9f",
    "mov eax, 18", // pwrite64
    "mov rsi, r15",
    "call 5f",
    "test r14d, 7",
    "jnz 3f",
    "mov eax, 74", // fsync
    "mov edi, r12d",
    "call 4f",
    "3: cmp r14, 1",
    "je 3f",
    "lea rcx, [r14 - 1]",
    "call 9f",
    "mov eax, 17", // pread64
    "lea rsi, [r15 + 4096]",
    "call 5f",
    "lea rdi, [r15 + 4096]",
    "lea rax, [r14 - 1]",
    "mov ecx, 512",
    "repe scasq",
    "jne 6f",
    "test r14d, 15",
    "jnz 3f",
    "lea eax, [rbx + 0x61]",
    "call 7f",
    "3: inc r14",
    "jmp 8b",
    // The position of the block for the number in `rcx`.
    "9: and ecx, 63",
    "mov r10d, ebx",
    "shl r10d, 6",
    "add r10d, ecx",
    "shl r10d, 12",
    "ret",
    // Reads or writes a block.
    "5: mov edi, r12d",
    "mov edx, 4096",
    "syscall",
    "cmp rax, 4096",
    "jne 6f",
    "ret",
    // Makes a system call.
    "4: syscall",
    "test rax, rax",
    "js 6f",
    "ret",
    "6: mov eax, 0x58",
    "call 7f",
    "3: mov eax, 34", // pause
    "syscall",
    "jmp 3b",
    // Prints the letter in `al`.
    "7: mov [r15 + 8192], al",
    "mov eax, 1", // write
    "mov edi, 1",
    "lea rsi, [r15 + 8192]",
    "mov edx, 1",
    "syscall",
    "ret",
    "20: .asciz \"/dev\"",
    "21: .asciz \"devtmpfs\"",
    "22: .asciz \"/dev/vda\"",
);

/// The only file in it is the program. It uses `/dev/vda` if the letter is `a`.
pub fn initramfs(letter: char) -> Vec<u8> {
    let name = b"/dev/vda\0";
    let mut code = writing_init().to_vec();
    let places = code.windows(name.len()).enumerate();
    let place = places.rev().find(|(_, bytes)| bytes == name).unwrap().0;
    code[place + 7] = letter as u8;
    boot::cpio("init", &boot::elf(&code))
}

/// Every write before the last one of its process is on the disk. Returns the last number of each.
pub fn check_disk(path: &Path) -> Vec<u64> {
    let content = fs::read(path).unwrap();
    assert_eq!(content.len(), SIZE);
    let processes = content.chunks(BLOCKS * BLOCK).map(|blocks| {
        let numbers = blocks.chunks(BLOCK).map(|block| {
            let mut numbers = block.as_chunks().0.iter().map(|n| u64::from_le_bytes(*n));
            let first = numbers.next().unwrap();
            assert!(numbers.all(|n| n == first), "a part of a block is old");
            first
        });
        let numbers: Vec<_> = numbers.collect();
        let last = *numbers.iter().max().unwrap();
        for back in 0..BLOCKS as u64 {
            let expected = last.saturating_sub(back);
            assert_eq!(numbers[(expected % BLOCKS as u64) as usize], expected);
        }
        last
    });
    processes.collect()
}
