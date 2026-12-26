//! Linux with the driver for the VM Generation ID.

use super::boot::{cpio_files, elf, generation_id_module};

/// Linux prints this when it has a new seed for its random numbers for this reason.
pub const RESEEDED: &str = "random: crng reseeded due to virtual machine fork";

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

/// An initramfs whose program prints `TiVisor: ready.` when it has loaded the driver, and
/// `TiVisor: pressed.` for each press of the power button.
pub fn generation_initramfs() -> Vec<u8> {
    let init = elf(generation_init());
    let module = generation_id_module();
    cpio_files(&[("init", &init), ("vmgenid.ko.zst", &module)])
}
