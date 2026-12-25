//! A guest with a disk request that is much longer than its RAM.

/// Defines a function that returns assembled code, like `machine_code`. The code sends a request
/// to the virtio-blk device in slot 2, which reads nearly 4 GiB to the same RAM again and again.
/// That is the longest that the device accepts. It needs 64 MiB of RAM. The other lines follow
/// while the device works.
macro_rules! long_request {
    ($name:ident, $($line:literal),+ $(,)?) => {
        machine_code!(
            $name,
            "mov ebx, 0xe0010000", // configuration space of slot 2
            "mov dword ptr [rbx + 0x10], 0xc0000000",
            "mov dword ptr [rbx + 0x14], 0",
            "mov word ptr [rbx + 4], 6", // memory and bus master
            "mov ebx, 0xc0000000",
            "mov byte ptr [rbx + 0x14], 3", // ACKNOWLEDGE and DRIVER
            "mov dword ptr [rbx + 8], 1",
            "mov dword ptr [rbx + 12], 1",   // VERSION_1
            "mov byte ptr [rbx + 0x14], 11", // FEATURES_OK
            "mov word ptr [rbx + 0x16], 0",
            "mov word ptr [rbx + 0x18], 256",
            "mov dword ptr [rbx + 0x20], 0x3000000",
            "mov dword ptr [rbx + 0x24], 0",
            "mov dword ptr [rbx + 0x28], 0x3010000",
            "mov dword ptr [rbx + 0x2c], 0",
            "mov dword ptr [rbx + 0x30], 0x3020000",
            "mov dword ptr [rbx + 0x34], 0",
            "mov word ptr [rbx + 0x1c], 1",
            "mov byte ptr [rbx + 0x14], 15", // DRIVER_OK
            // The header, which asks for a read of sector 0.
            "mov edi, 0x3000000",
            "mov dword ptr [rdi], 0x3030000",
            "mov dword ptr [rdi + 8], 16",
            "mov dword ptr [rdi + 12], 0x10001",
            "mov ecx, 1",
            "2: add edi, 16",
            "mov dword ptr [rdi], 0x2000000",
            "mov dword ptr [rdi + 8], 0x1000000",
            "lea eax, [rcx + 1]",
            "shl eax, 16",
            "or eax, 3",
            "mov [rdi + 12], eax",
            "inc ecx",
            "cmp ecx, 255",
            "jne 2b",
            // The status.
            "add edi, 16",
            "mov dword ptr [rdi], 0x3031000",
            "mov dword ptr [rdi + 8], 1",
            "mov dword ptr [rdi + 12], 2",
            "mov word ptr [0x3010002], 1", // the index of the available ring
            "mfence",
            "mov word ptr [rbx + 0x3000], 0",
            $($line,)+
        );
    };
}
