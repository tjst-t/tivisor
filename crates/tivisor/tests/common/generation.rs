//! Linux with the driver for the VM Generation ID.

#![allow(dead_code, reason = "no test file uses everything")]

use std::fmt::Display;

use super::boot::{cpio_files, elf, generation_id_module};

/// Linux prints this when it has a new seed for its random numbers for this reason.
pub const RESEEDED: &str = "random: crng reseeded due to virtual machine fork";

// Loads the driver for the VM Generation ID. For each press of the power button, it reads the value
// from the memory, prints it, and reports the press.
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
    "sub rsp, 96",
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
    "mov eax, 2", // open
    "lea rdi, [rip + 17f]",
    "xor esi, esi",
    "call 4f",
    "mov edi, eax",
    "mov eax, 17", // pread64
    "mov rsi, rsp",
    "mov edx, 16",
    "mov r10d, 0xdf010",
    "call 4f",
    "mov eax, 3", // close
    "call 4f",
    // The line, with the digits of each byte.
    "lea rdi, [rsp + 32]",
    "lea rsi, [rip + 19f]",
    "mov ecx, 14",
    "rep movsb",
    "xor ecx, ecx",
    "7: movzx eax, byte ptr [rsp + rcx]",
    "mov edx, eax",
    "shr eax, 4",
    "and edx, 15",
    "lea rsi, [rip + 18f]",
    "mov al, byte ptr [rsi + rax]",
    "mov ah, byte ptr [rsi + rdx]",
    "mov word ptr [rdi + 2 * rcx], ax",
    "inc ecx",
    "cmp ecx, 16",
    "jne 7b",
    "mov byte ptr [rdi + 32], 10",
    "lea rsi, [rsp + 32]",
    "mov edx, 47",
    "call 2f",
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
    "17: .asciz \"/dev/mem\"",
    "18: .ascii \"0123456789abcdef\"",
    "19: .ascii \"TiVisor: id = \"",
);

/// An initramfs whose program prints `TiVisor: ready.` when it has loaded the driver, and
/// `TiVisor: pressed.` for each press of the power button. Before that, it prints [`the_id`].
pub fn generation_initramfs() -> Vec<u8> {
    let init = elf(generation_init());
    let module = generation_id_module();
    cpio_files(&[("init", &init), ("vmgenid.ko.zst", &module)])
}

/// What the program of [`generation_initramfs`] prints if it finds this value in the memory. It has
/// the 32 digits of the value, in the order of the bytes.
pub fn the_id(id: impl Display) -> String {
    format!("TiVisor: id = {id}\r\n")
}
