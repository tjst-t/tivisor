//! Which features of the CPU the guest sees (S-V1).
//!
//! Only what [`LEAVES`] names is shown. A newer kernel or CPU can have features whose state
//! nobody here saves, and a restored guest would lose it. Everything that is not named
//! becomes 0, and [`HiddenFeature`] tells what that was.
//!
//! A feature may be named if it has no state, or if its state is saved (S-L1). The state is
//! in the registers and the XSAVE data of `vcpu_state.rs`, or in the MSRs of
//! `vcpu_state/msrs.rs`. These have state that is saved, or none of their own:
//!
//! | Feature | Its state |
//! |---|---|
//! | SSE, AVX, AVX-512, AVX10, MPX, PKU | XSAVE data |
//! | Features that CR0, CR3, CR4 or EFER enable, such as PCID, UMIP, LA57, LAM, LASS, automatic IBRS | special registers |
//! | `TSC_ADJUST`, `RDTSCP`, `SPEC_CTRL` and its bits, `VIRT_SSBD`, RTM (`TSX_CTRL`), WAITPKG (`UMWAIT_CONTROL`), bus lock detection (`DEBUGCTL`), PAT, SYSENTER, performance counters | MSRs |
//! | MTRRs, machine checks | MSRs that KVM does not list |
//! | TSC deadline, x2APIC | LAPIC |
//! | Paravirtual features of KVM | MSRs, MP state |
//! | Other additions to the instructions, and what only informs | none |
//!
//! These are known, and hidden:
//!
//! | Hidden | Where | Why |
//! |---|---|---|
//! | VMX | leaf 1 ECX 5 | Nested virtualization is off, and its state is not saved. |
//! | SVM | leaf 0x80000001 ECX 2, leaf 0x8000000A | As VMX. |
//! | PDCM | leaf 1 ECX 15 | It announces `PERF_CAPABILITIES`, which has the format of the LBR and of PEBS. Without it, guests also do not write performance counters in full width. |
//! | Debug store, PEBS | leaf 1 ECX 2 and 4, EDX 21 | They need `PERF_CAPABILITIES`. |
//! | Last branch records (LBR) | leaf 7 EDX 19, leaf 0x1C, leaf 0xD.15, leaf 0x80000022 EAX 1 | KVM does not list the MSRs. It reads them as 0 when the CPU has been used by others, and drops what is written. |
//! | Shadow stacks, indirect branch tracking (CET) | leaf 7 ECX 7 and EDX 20, leaf 7.1 EDX 18, leaves 0xD.11 and 0xD.12 | Not supported yet. The shadow stack pointer is not saved. |
//! | SGX | leaf 7 EBX 2, ECX 30, EDX 1, leaf 0x12 | Nothing outside of an enclave can read its memory. |
//! | Processor trace | leaf 7 EBX 25, leaf 0x14 | The MSRs are not checked. |
//! | AMX | leaf 7 EDX 22, 24 and 25, leaf 7.1 EAX 21 and EDX 8, leaves 0xD.17, 0xD.18, 0x1D and 0x1E, leaf 0xD.1 EAX 4 | KVM offers the tiles only to a VMM that has asked the kernel for them, which TiVisor does not. Without them, the instructions do not work. |
//! | Supervisor protection keys (PKS), user interrupts, FRED, HRESET, Key Locker, PASID, APX | leaf 7 ECX 31, EDX 5, leaf 7.1 EAX 17 and 22, leaf 7 ECX 23, leaf 0x19, leaf 7 ECX 29, leaf 0xD.10, leaf 0xD.14, leaf 7.1 EDX 21, leaf 0xD.19 | They have new registers or MSRs that are not saved. |
//! | `APERF` and `MPERF` | leaf 6 ECX 0 | The counters are not saved. |
//! | Workarounds that the OS can see (OSVW) | leaf 0x80000001 ECX 9 | KVM does not list the MSRs. They only describe CPUs that are older than Zen. |
//! | Memory encryption (SME, SEV) | leaf 0x8000001F | The key stays in the CPU. |

use std::fmt;

use kvm_bindings::{CpuId, kvm_cpuid_entry2};

/// The XSAVE components that the guest sees: x87 and SSE, AVX, MPX, AVX-512, PKRU.
const COMPONENTS: u32 = 0x2ff;

/// The register has a value and no bits for features.
const ALL: u32 = u32::MAX;

/// Bits from the first to the last number.
const fn bits(first: u32, last: u32) -> u32 {
    (ALL >> (31 - last)) & (ALL << first)
}

/// Leaf, its only known subleaf if there are several, and what remains of EAX, EBX, ECX and
/// EDX. Leaves 0xB, 0x1F and 0x80000026 are not here, because they are calculated.
const LEAVES: &[(u32, Option<u32>, [u32; 4])] = &[
    (0x0, None, [ALL; 4]),
    (0x1, None, [ALL, ALL, LEAF1_ECX, LEAF1_EDX]),
    // Caches and TLBs.
    (0x2, None, [ALL; 4]),
    (0x4, None, [ALL; 4]),
    // The timer of the LAPIC does not stop (ARAT).
    (0x6, None, [1 << 2, 0, 0, 0]),
    // The highest subleaf is adjusted below.
    (0x7, Some(0), [ALL, LEAF7_EBX, LEAF7_ECX, LEAF7_EDX]),
    // ECX 5: MSR_IMM.
    (0x7, Some(1), [LEAF7_1_EAX, 0, 1 << 5, LEAF7_1_EDX]),
    // Bits of SPEC_CTRL, and that the CPU does not have two problems.
    (0x7, Some(2), [0, 0, 0, bits(0, 5) | 1 << 7]),
    // Performance counters.
    (0xa, None, [ALL; 4]),
    (0xd, Some(0), [COMPONENTS, ALL, ALL, 0]),
    // XSAVEOPT, XSAVEC, XGETBV with ECX=1, XSAVES. There are no supervisor components.
    (0xd, Some(1), [bits(0, 3), ALL, 0, 0]),
    // Frequencies.
    (0x15, None, [ALL; 4]),
    (0x16, None, [ALL; 4]),
    // Version of AVX10, and its vector lengths.
    (0x24, Some(0), [0, ALL, 0, 0]),
    // Name of the hypervisor.
    (0x4000_0000, None, [ALL; 4]),
    (0x4000_0001, None, [KVM_FEATURES, 0, 0, 0]),
    (0x8000_0000, None, [ALL; 4]),
    (
        0x8000_0001,
        None,
        [ALL, ALL, LEAF80000001_ECX, LEAF80000001_EDX],
    ),
    // Name of the CPU, caches and TLBs.
    (0x8000_0002, None, [ALL; 4]),
    (0x8000_0003, None, [ALL; 4]),
    (0x8000_0004, None, [ALL; 4]),
    (0x8000_0005, None, [ALL; 4]),
    (0x8000_0006, None, [ALL; 4]),
    // Recovery from machine checks. The TSC has a constant rate.
    (0x8000_0007, None, [0, bits(0, 1), 0, 1 << 8]),
    // Widths of addresses and IDs.
    (0x8000_0008, None, [ALL, LEAF80000008_EBX, ALL, 0]),
    // TLBs, and how fast some instructions are.
    (0x8000_0019, None, [ALL, ALL, 0, 0]),
    (0x8000_001a, None, [ALL, 0, 0, 0]),
    // Caches, IDs.
    (0x8000_001d, None, [ALL; 4]),
    (0x8000_001e, None, [ALL; 4]),
    // ECX: the CPU does not have the TSA problems.
    (0x8000_0021, None, [LEAF80000021_EAX, 0, bits(1, 2), 0]),
    // Performance counters, version 2, and their number.
    (0x8000_0022, None, [1 << 0, ALL, 0, 0]),
];

/// SSE3, PCLMULQDQ, MONITOR, SSSE3, SDBG, FMA, CMPXCHG16B, PCID, then without a gap: SSE4.1,
/// SSE4.2, x2APIC, MOVBE, POPCNT, TSC deadline, AES, XSAVE, OSXSAVE, AVX, F16C, RDRAND,
/// hypervisor.
const LEAF1_ECX: u32 = bits(0, 1) | 1 << 3 | 1 << 9 | bits(11, 13) | 1 << 17 | bits(19, 31);

/// FPU to APIC, SYSENTER to PSE36, CLFLUSH, MMX to SS, HTT.
const LEAF1_EDX: u32 = bits(0, 9) | bits(11, 17) | 1 << 19 | bits(23, 28);

/// All but SGX (2), the control and monitoring of caches (12, 15), PCOMMIT (22) and the
/// processor trace (25).
const LEAF7_EBX: u32 = !(1 << 2 | 1 << 12 | 1 << 15 | 1 << 22 | 1 << 25);

/// PREFETCHWT1, AVX512_VBMI, UMIP, PKU, OSPKE, WAITPKG, AVX512_VBMI2, GFNI, VAES,
/// VPCLMULQDQ, AVX512_VNNI, AVX512_BITALG, AVX512_VPOPCNTDQ, LA57, RDPID, bus lock
/// detection, CLDEMOTE, MOVDIRI, MOVDIR64B.
const LEAF7_ECX: u32 =
    bits(0, 6) | bits(8, 12) | 1 << 14 | 1 << 16 | 1 << 22 | bits(24, 25) | bits(27, 28);

/// AVX512_4VNNIW, AVX512_4FMAPS, FSRM, AVX512_VP2INTERSECT, MD_CLEAR, SERIALIZE, TSXLDTRK,
/// AVX512_FP16, SPEC_CTRL, STIBP, L1D_FLUSH, ARCH_CAPABILITIES, SSBD.
const LEAF7_EDX: u32 =
    bits(2, 4) | 1 << 8 | 1 << 10 | 1 << 14 | 1 << 16 | 1 << 23 | bits(26, 29) | 1 << 31;

/// SHA512, SM3, SM4, RAO-INT, AVX-VNNI, AVX512_BF16, LASS, CMPCCXADD, fast short string
/// instructions, LKGS, WRMSRNS, AVX-IFMA, LAM, MOVRS.
const LEAF7_1_EAX: u32 = bits(0, 7) | bits(10, 12) | bits(18, 19) | 1 << 23 | 1 << 26 | 1 << 31;

/// AVX-VNNI-INT8, AVX-NE-CONVERT, AVX-VNNI-INT16, PREFETCHI, AVX10.
const LEAF7_1_EDX: u32 = bits(4, 5) | 1 << 10 | 1 << 14 | 1 << 19;

/// Clock (both kinds and its stable bit), no delay for I/O, asynchronous page faults, steal
/// time, PV EOI, wake-up of halted vCPUs, TLB flush, IPIs, polling, yield.
const KVM_FEATURES: u32 = bits(0, 1) | bits(3, 7) | bits(9, 14) | 1 << 24;

/// LAHF, several cores, CR8 in 32-bit mode, LZCNT, SSE4A, misaligned SSE, PREFETCHW, XOP,
/// FMA4, TBM, topology extensions, performance counters of the core.
const LEAF80000001_ECX: u32 = bits(0, 1) | bits(4, 8) | 1 << 11 | 1 << 16 | bits(21, 23);

/// AMD repeats the bits of leaf 1 here. SYSCALL, NX, MMXEXT, FXSR_OPT, 1 GiB pages, RDTSCP,
/// 64-bit mode, 3DNow.
const LEAF80000001_EDX: u32 = bits(0, 9) | bits(11, 17) | 1 << 20 | bits(22, 27) | bits(29, 31);

/// CLZERO, XSAVEERPTR, WBNOINVD, IBPB, IBRS, STIBP, the preferences for these (16 to 19),
/// SSBD, VIRT_SSBD, SSB_NO, PSFD, BTC_NO, IBPB_RET.
const LEAF80000008_EBX: u32 =
    1 << 0 | 1 << 2 | 1 << 9 | 1 << 12 | bits(14, 19) | bits(24, 26) | bits(28, 30);

/// No breakpoints for nested data, FS and GS base without serialization, LFENCE that
/// serializes, VERW that clears buffers, null selectors that clear the base, automatic IBRS,
/// no SMM control, fast string instructions, PREFETCHI, SBPB, IBPB for all branches, SRSO_NO
/// for both kinds.
const LEAF80000021_EAX: u32 = bits(0, 2) | bits(5, 6) | bits(8, 11) | 1 << 20 | bits(27, 30);

/// Bits in the CPUID of KVM that the guest does not see.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HiddenFeature {
    /// Leaf and subleaf.
    pub leaf: (u32, u32),
    /// Name of the register.
    pub register: &'static str,
    /// The bits, or the value if the leaf is not known.
    pub bits: u32,
}

impl fmt::Display for HiddenFeature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            leaf: (leaf, subleaf),
            register,
            bits,
        } = self;
        write!(f, "CPUID {leaf:#x}.{subleaf:#x} {register}: {bits:#010x}")
    }
}

/// What remains of the registers of a leaf.
fn known(function: u32, index: u32) -> [u32; 4] {
    if function == 0xd && index >= 2 {
        let is_shown = index < 32 && COMPONENTS >> index & 1 == 1;
        return if is_shown { [ALL; 4] } else { [0; 4] };
    }
    let mut leaves = LEAVES.iter();
    let leaf = leaves.find(|(f, i, _)| *f == function && i.is_none_or(|i| i == index));
    leaf.map_or([0; 4], |(_, _, registers)| *registers)
}

/// The known features of `supported`, and those that the guest does not see.
pub(super) fn split(supported: &CpuId) -> (Vec<kvm_cpuid_entry2>, Vec<HiddenFeature>) {
    let mut shown = Vec::new();
    let mut hidden = Vec::new();
    for e in supported.as_slice() {
        // These are calculated.
        if matches!(e.function, 0xb | 0x1f | 0x8000_0026) {
            continue;
        }
        let known = known(e.function, e.index);
        let mut e = *e;
        let registers = [
            ("EAX", &mut e.eax),
            ("EBX", &mut e.ebx),
            ("ECX", &mut e.ecx),
            ("EDX", &mut e.edx),
        ];
        for ((register, value), known) in registers.into_iter().zip(known) {
            if *value & !known != 0 {
                hidden.push(HiddenFeature {
                    leaf: (e.function, e.index),
                    register,
                    bits: *value & !known,
                });
            }
            *value &= known;
        }
        if known != [0; 4] {
            shown.push(e);
        }
    }
    adjust_sizes(&mut shown);
    (shown, hidden)
}

/// Corrects the numbers that depend on what is left.
fn adjust_sizes(entries: &mut [kvm_cpuid_entry2]) {
    // Where each XSAVE component ends. The first two are always in the first 576 bytes.
    let components = entries.iter().filter(|e| e.function == 0xd && e.index >= 2);
    let size = components
        .map(|e| e.eax.saturating_add(e.ebx))
        .fold(576, u32::max);
    for e in entries {
        match (e.function, e.index) {
            // The highest subleaf.
            (0x7, 0) => e.eax = e.eax.min(2),
            // KVM calculates EBX when the guest changes XCR0.
            (0xd, 0) => e.ecx = size,
            _ => {}
        }
    }
}
