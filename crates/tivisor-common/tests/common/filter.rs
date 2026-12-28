//! Executes a filter for system calls like the kernel. The tests of several crates use this file.

use tivisor_common::seccomp::Allowed;

/// `AUDIT_ARCH_X86_64` in `linux/audit.h`.
pub const X86_64: u32 = 0xc000_003e;

/// Answers what the kernel does with a filter.
pub trait Evaluate {
    fn action(&self, arch: u32, call: u32, arguments: [u64; 6]) -> u32;
    fn action_of<const N: usize>(&self, call: libc::c_long, arguments: [u64; N]) -> u32;
    fn permits<const N: usize>(&self, call: libc::c_long, arguments: [u64; N]) -> bool;
}

impl Evaluate for Allowed {
    /// What the kernel does for a call. This executes the program like the kernel.
    fn action(&self, arch: u32, call: u32, arguments: [u64; 6]) -> u32 {
        let data = |offset: u32| match offset {
            0 => call,
            4 => arch,
            _ => {
                let offset = offset as usize - 16;
                (arguments[offset / 8] >> (offset % 8 * 8)) as u32
            }
        };
        let program = self.program();
        assert!(program.len() <= libc::BPF_MAXINSNS as usize);
        let (mut position, mut value) = (0, 0);
        loop {
            let instruction = program[position];
            position += 1;
            let k = instruction.k;
            let test = match u32::from(instruction.code) {
                0x20 => {
                    value = data(k);
                    continue;
                }
                0x06 => return k,
                0x15 => value == k,
                0x45 => value & k != 0,
                code => panic!("unexpected instruction {code:#x}"),
            };
            position += usize::from(if test { instruction.jt } else { instruction.jf });
        }
    }

    /// What the kernel does for a call, for example `SECCOMP_RET_ALLOW`.
    fn action_of<const N: usize>(&self, call: libc::c_long, arguments: [u64; N]) -> u32 {
        let mut all = [0; 6];
        all[..N].copy_from_slice(&arguments);
        self.action(X86_64, call as u32, all)
    }

    fn permits<const N: usize>(&self, call: libc::c_long, arguments: [u64; N]) -> bool {
        match self.action_of(call, arguments) {
            libc::SECCOMP_RET_ALLOW => true,
            libc::SECCOMP_RET_KILL_PROCESS => false,
            action => panic!("unexpected action {action:#x}"),
        }
    }
}
