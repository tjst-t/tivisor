//! Whether a guest can have a value of EFER (S-L2).
//!
//! KVM also refuses wrong values. But a saved state is not trusted, and its checks must not depend
//! on the host alone, so they are the same here with every kernel.
//!
//! | Bit | Name | The guest can use it if its CPUID has |
//! |---|---|---|
//! | 0 | SCE | SYSCALL, bit 11 of 0x80000001 EDX |
//! | 8, 10 | LME, LMA | long mode, bit 29 of 0x80000001 EDX |
//! | 11 | NXE | NX, bit 20 of 0x80000001 EDX |
//! | 13 | LMSLE | AMD: long mode, and not `EferLmsleUnsupported`, bit 20 of 0x80000008 EBX |
//! | 14 | FFXSR | AMD: FFXSR, bit 25 of 0x80000001 EDX |
//! | 15 | TCE | AMD: TCE, bit 17 of 0x80000001 ECX |
//! | 21 | AIBRSE | AMD: automatic IBRS, bit 8 of 0x80000021 EAX |
//!
//! No guest can use the others: they are reserved, or belong to features that TiVisor hides (SVME,
//! MCOMMIT, INTWB, UAIE, EnhancedTlbi). When TiVisor shows one of these, its bit belongs here.
//!
//! The sources are section 2.2.1 of the Intel SDM, volume 3A (September 2026), and sections 3.1.7
//! and 14.6.2 of the AMD APM, volume 2 (revision 3.46).

use kvm_bindings::{CpuId, kvm_sregs2};

use super::StateError;
use super::msrs::{Register, cpuid_register, has_vendor};

const SCE: u64 = 1 << 0;
const LME: u64 = 1 << 8;
const LMA: u64 = 1 << 10;
const NXE: u64 = 1 << 11;
const LMSLE: u64 = 1 << 13;
const FFXSR: u64 = 1 << 14;
const TCE: u64 = 1 << 15;
const AIBRSE: u64 = 1 << 21;

const CR0_PG: u64 = 1 << 31;
const CR4_PAE: u64 = 1 << 5;

/// The bits that a guest with this CPUID can set.
pub(super) fn usable_bits(cpuid: &CpuId) -> u64 {
    let bit =
        |function, register, bit: u32| cpuid_register(cpuid, function, 0, register) >> bit & 1 == 1;
    let is_amd = has_vendor(cpuid, b"AuthenticAMD");
    let long_mode = bit(0x8000_0001, Register::Edx, 29);
    // The CPUID can only tell that this one is missing.
    let has_limits = long_mode && !bit(0x8000_0008, Register::Ebx, 20);
    let features = [
        (SCE, bit(0x8000_0001, Register::Edx, 11)),
        (LME | LMA, long_mode),
        (NXE, bit(0x8000_0001, Register::Edx, 20)),
        (LMSLE, is_amd && has_limits),
        (FFXSR, is_amd && bit(0x8000_0001, Register::Edx, 25)),
        (TCE, is_amd && bit(0x8000_0001, Register::Ecx, 17)),
        (AIBRSE, is_amd && bit(0x8000_0021, Register::Eax, 8)),
    ];
    let usable = features.into_iter().filter(|(_, is_usable)| *is_usable);
    usable.fold(0, |all, (bits, _)| all | bits)
}

/// Fails if EFER has bits that are not `usable`, or contradicts CR0 or CR4. The other bits of
/// those are left to KVM.
pub(super) fn check(registers: &kvm_sregs2, usable: u64) -> Result<(), StateError> {
    let &kvm_sregs2 { cr0, cr4, efer, .. } = registers;
    if efer & !usable != 0 {
        return Err(StateError::UnusableEfer(efer & !usable));
    }
    // The CPU sets LMA when LME and paging are both on. The guest cannot change LME while paging
    // is on.
    let is_active = efer & LME != 0 && cr0 & CR0_PG != 0;
    if (efer & LMA != 0) != is_active {
        return Err(StateError::Conflict("LMA bit of EFER", "LME bit or CR0"));
    }
    // The long mode cannot begin without PAE, and PAE cannot end in it.
    if is_active && cr4 & CR4_PAE == 0 {
        return Err(StateError::Conflict("LMA bit of EFER", "CR4"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use kvm_bindings::kvm_cpuid_entry2;

    use super::*;

    const INTEL: &[u8; 12] = b"GenuineIntel";
    const AMD: &[u8; 12] = b"AuthenticAMD";

    /// The registers of 0x80000001 ECX and EDX, 0x80000008 EBX and 0x80000021 EAX.
    fn cpu(vendor: &[u8; 12], [ecx1, edx1, ebx8, eax21]: [u32; 4]) -> CpuId {
        let part = |i: usize| u32::from_le_bytes(vendor[i..i + 4].try_into().unwrap());
        let leaf = |function, [eax, ebx, ecx, edx]: [u32; 4]| kvm_cpuid_entry2 {
            function,
            eax,
            ebx,
            ecx,
            edx,
            ..Default::default()
        };
        CpuId::from_entries(&[
            leaf(0, [1, part(0), part(8), part(4)]),
            leaf(0x8000_0001, [0, 0, ecx1, edx1]),
            leaf(0x8000_0008, [0, ebx8, 0, 0]),
            leaf(0x8000_0021, [eax21, 0, 0, 0]),
        ])
        .unwrap()
    }

    /// The numbers of the bits that `check` accepts. The registers fit to the mode.
    fn accepted(cpuid: &CpuId) -> Vec<u32> {
        let usable = usable_bits(cpuid);
        let is_accepted = |bit: &u32| {
            let efer = 1 << bit;
            // LMA is always together with LME.
            let (cr0, efer) = if efer == LMA {
                (CR0_PG | 1, LMA | LME)
            } else {
                (1, efer)
            };
            let registers = kvm_sregs2 {
                cr0,
                cr4: CR4_PAE,
                efer,
                ..Default::default()
            };
            match check(&registers, usable) {
                Ok(()) => true,
                Err(StateError::UnusableEfer(bits)) => {
                    assert_eq!(bits, efer);
                    false
                }
                Err(e) => panic!("{bit}: {e}"),
            }
        };
        (0..64).filter(is_accepted).collect()
    }

    #[test]
    fn every_bit_needs_its_feature() {
        const ALL: u32 = u32::MAX;
        for (vendor, registers, expected) in [
            // A CPU with every feature. LMSLE is missing if the bit is set.
            (INTEL, [ALL; 4], vec![0, 8, 10, 11]),
            (AMD, [ALL; 4], vec![0, 8, 10, 11, 14, 15, 21]),
            (
                AMD,
                [ALL, ALL, !(1 << 20), ALL],
                vec![0, 8, 10, 11, 13, 14, 15, 21],
            ),
            (INTEL, [ALL, ALL, 0, ALL], vec![0, 8, 10, 11]),
            (b"unknown  CPU", [ALL, ALL, 0, ALL], vec![0, 8, 10, 11]),
            // Nothing.
            (INTEL, [0; 4], vec![]),
            (AMD, [0; 4], vec![]),
            // One feature each.
            (INTEL, [0, 1 << 11, 0, 0], vec![0]),
            (INTEL, [0, 1 << 29, 0, 0], vec![8, 10]),
            (INTEL, [0, 1 << 20, 0, 0], vec![11]),
            (AMD, [0, 1 << 11, 0, 0], vec![0]),
            (AMD, [0, 1 << 29, 0, 0], vec![8, 10, 13]),
            (AMD, [0, 1 << 29, 1 << 20, 0], vec![8, 10]),
            (AMD, [0, 1 << 20, 0, 0], vec![11]),
            (AMD, [0, 1 << 25, 0, 0], vec![14]),
            (AMD, [1 << 17, 0, 0, 0], vec![15]),
            (AMD, [0, 0, 0, 1 << 8], vec![21]),
            // All others together.
            (AMD, [!(1 << 17), !0x2210_0800, ALL, !(1 << 8)], vec![]),
        ] {
            let result = accepted(&cpu(vendor, registers));
            assert_eq!(result, expected, "{registers:x?}");
        }
        assert_eq!(accepted(&CpuId::from_entries(&[]).unwrap()), []);
    }

    /// Every combination of the bits that make up the mode.
    #[test]
    fn the_long_mode_is_active_exactly_with_paging() {
        let conflict = |other| Err(StateError::Conflict("LMA bit of EFER", other));
        for number in 0..16 {
            let [pg, pae, lme, lma] = [0, 1, 2, 3].map(|bit| number >> bit & 1 == 1);
            let set = |is_set, bit| if is_set { bit } else { 0 };
            // Neither depends on the mode.
            for others in [0, SCE, NXE, SCE | NXE] {
                let registers = kvm_sregs2 {
                    cr0: set(pg, CR0_PG) | 1,
                    cr4: set(pae, CR4_PAE),
                    efer: set(lme, LME) | set(lma, LMA) | others,
                    ..Default::default()
                };
                let expected = match (pg, lme, lma, pae) {
                    // Real mode, or protected mode with 32 bits. The long mode may be prepared.
                    (false, _, false, _) => Ok(()),
                    // Paging with 32 bits.
                    (true, false, false, _) => Ok(()),
                    (true, true, true, true) => Ok(()),
                    (true, true, true, false) => conflict("CR4"),
                    _ => conflict("LME bit or CR0"),
                };
                let result = check(&registers, SCE | LME | LMA | NXE);
                assert_eq!(result, expected, "{:?} {others:#x}", [pg, pae, lme, lma]);
            }
        }
    }
}
