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
//! | Features that CR0, CR3, CR4 or EFER enable, such as PCID, UMIP, LA57, LAM, LASS, automatic IBRS, TCE | special registers |
//! | `TSC_ADJUST`, `RDTSCP`, `SPEC_CTRL` and its bits, `VIRT_SSBD`, RTM (`TSX_CTRL`), WAITPKG (`UMWAIT_CONTROL`), bus lock detection (`DEBUGCTL`), PAT, SYSENTER, performance counters | MSRs |
//! | MTRRs, machine checks | MSRs that KVM does not list |
//! | TSC deadline, x2APIC | LAPIC |
//! | Paravirtual features of KVM | MSRs, MP state |
//! | Other additions to the instructions, and what only informs | none |
//!
//! [`HIDDEN`] names what is hidden on purpose. Other hidden bits are new to TiVisor.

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
    // More errors than a bank can report are not always fatal. The TSC has a constant rate.
    (0x8000_0007, None, [0, 1 << 0, 0, 1 << 8]),
    // Widths of addresses and IDs, number of threads.
    (
        0x8000_0008,
        None,
        [ALL, LEAF80000008_EBX, bits(0, 7) | bits(12, 15), 0],
    ),
    // TLBs, and how fast some instructions are.
    (0x8000_0019, None, [ALL, ALL, 0, 0]),
    (0x8000_001a, None, [ALL, 0, 0, 0]),
    // Caches, IDs.
    (0x8000_001d, None, [ALL; 4]),
    (0x8000_001e, None, [ALL; 4]),
    // ECX: the CPU does not have the TSA problems.
    (0x8000_0021, None, [LEAF80000021_EAX, 0, bits(1, 2), 0]),
    // Performance counters, version 2, and their number in a core.
    (0x8000_0022, None, [1 << 0, bits(0, 3), 0, 0]),
];

/// [`LEAVES`] on a CPU of Intel or AMD, for a comparison with older versions.
#[cfg(test)]
pub(crate) fn shown(on_amd: bool) -> Vec<(u32, Option<u32>, [u32; 4])> {
    let mut leaves = LEAVES.to_vec();
    for (function, index, registers) in &mut leaves {
        if on_amd {
            let hidden = hidden_on_amd(*function, index.unwrap_or(0));
            *registers = std::array::from_fn(|i| registers[i] & !hidden[i]);
        }
    }
    leaves
}

/// SSE3, PCLMULQDQ, MONITOR, SSSE3, FMA, CMPXCHG16B, PCID, then without a gap: SSE4.1,
/// SSE4.2, x2APIC, MOVBE, POPCNT, TSC deadline, AES, XSAVE, OSXSAVE, AVX, F16C, RDRAND,
/// hypervisor.
const LEAF1_ECX: u32 = bits(0, 1) | 1 << 3 | 1 << 9 | bits(12, 13) | 1 << 17 | bits(19, 31);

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
/// FMA4, TCE, TBM, topology extensions, performance counters of the core.
const LEAF80000001_ECX: u32 = bits(0, 1) | bits(4, 8) | 1 << 11 | bits(16, 17) | bits(21, 23);

/// AMD repeats the bits of leaf 1 here. SYSCALL, NX, MMXEXT, FXSR_OPT, 1 GiB pages, RDTSCP,
/// 64-bit mode, 3DNow.
const LEAF80000001_EDX: u32 = bits(0, 9) | bits(11, 17) | 1 << 20 | bits(22, 27) | bits(29, 31);

/// CLZERO, XSAVEERPTR, WBNOINVD, IBPB, IBRS, STIBP, the preferences for these (16 to 19),
/// SSBD, VIRT_SSBD, SSB_NO, PSFD, BTC_NO, IBPB_RET.
const LEAF80000008_EBX: u32 =
    1 << 0 | 1 << 2 | 1 << 9 | 1 << 12 | bits(14, 19) | bits(24, 26) | bits(28, 30);

/// No breakpoints for nested data, FS and GS base without serialization, LFENCE that
/// serializes, VERW that clears buffers, null selectors that clear the base, automatic IBRS,
/// no SMM control, fast string instructions (10, 11, 15, 19), larger L2 TLBs than leaf
/// 0x80000006 can tell, PREFETCHI, AVX512_BMM, SBPB, IBPB for all branches, SRSO_NO for both
/// kinds.
const LEAF80000021_EAX: u32 =
    bits(0, 2) | bits(5, 6) | bits(8, 11) | bits(14, 15) | bits(19, 20) | 1 << 23 | bits(27, 30);

/// A name, and where the feature is, in the form of [`LEAVES`].
type Hidden = (&'static str, &'static [(u32, Option<u32>, [u32; 4])]);

const LEAF7_EDX_ARCH_CAPABILITIES: u32 = 1 << 29;

/// What is hidden on purpose. The names follow the manuals of Intel and AMD, and the
/// documentation of KVM.
const HIDDEN: &[Hidden] = &[
    // Nested virtualization is off, and its state is not saved.
    ("VMX", &[(0x1, None, [0, 0, 1 << 5, 0])]),
    (
        "SVM",
        &[
            (0x8000_0001, None, [0, 0, 1 << 2 | 1 << 12, 0]),
            (0x8000_000a, None, [ALL; 4]),
        ],
    ),
    // It announces `PERF_CAPABILITIES`, which has the format of the LBR and of PEBS. Without
    // it, guests also do not write performance counters in full width.
    ("PDCM", &[(0x1, None, [0, 0, 1 << 15, 0])]),
    // They need `PERF_CAPABILITIES`.
    (
        "debug store, PEBS",
        &[(0x1, None, [0, 0, 1 << 2 | 1 << 4, 1 << 21])],
    ),
    // KVM does not list the MSRs. It reads them as 0 when the CPU has been used by others, and
    // drops what is written.
    (
        "LBR",
        &[
            (0x7, Some(0), [0, 0, 0, 1 << 19]),
            (0xd, Some(1), [0, 0, 1 << 15, 0]),
            (0xd, Some(15), [ALL; 4]),
            (0x1c, None, [ALL; 4]),
            (0x8000_0022, None, [bits(1, 2), bits(4, 9), 0, 0]),
        ],
    ),
    // Shadow stacks and indirect branch tracking are not supported yet. The shadow stack
    // pointer is not saved.
    (
        "CET",
        &[
            (0x7, Some(0), [0, 0, 1 << 7, 1 << 20]),
            (0x7, Some(1), [0, 0, 0, 1 << 18]),
            (0xd, Some(1), [0, 0, bits(11, 12), 0]),
            (0xd, Some(11), [ALL; 4]),
            (0xd, Some(12), [ALL; 4]),
        ],
    ),
    // Nothing outside of an enclave can read its memory.
    (
        "SGX",
        &[
            (0x7, Some(0), [0, 1 << 2, 1 << 30, 1 << 1]),
            (0x12, None, [ALL; 4]),
        ],
    ),
    // The MSRs are not checked.
    (
        "processor trace",
        &[
            (0x7, Some(0), [0, 1 << 25, 0, 0]),
            (0xd, Some(1), [0, 0, 1 << 8, 0]),
            (0xd, Some(8), [ALL; 4]),
            (0x14, None, [ALL; 4]),
        ],
    ),
    // KVM offers the tiles only to a VMM that has asked the kernel for them, which TiVisor
    // does not. Without them, the instructions do not work.
    (
        "AMX",
        &[
            (0x7, Some(0), [0, 0, 0, 1 << 22 | bits(24, 25)]),
            (0x7, Some(1), [1 << 21, 0, 0, 1 << 8]),
            (0xd, Some(0), [bits(17, 18), 0, 0, 0]),
            (0xd, Some(1), [1 << 4, 0, 0, 0]),
            (0xd, Some(17), [ALL; 4]),
            (0xd, Some(18), [ALL; 4]),
            (0x1d, None, [ALL; 4]),
            (0x1e, None, [ALL; 4]),
        ],
    ),
    // From here to APX, they have new registers or MSRs that are not saved.
    ("PKS", &[(0x7, Some(0), [0, 0, 1 << 31, 0])]),
    (
        "user interrupts",
        &[
            (0x7, Some(0), [0, 0, 0, 1 << 5]),
            (0xd, Some(1), [0, 0, 1 << 14, 0]),
            (0xd, Some(14), [ALL; 4]),
        ],
    ),
    ("FRED", &[(0x7, Some(1), [1 << 17, 0, 0, 0])]),
    (
        "HRESET",
        &[(0x7, Some(1), [1 << 22, 0, 0, 0]), (0x20, None, [ALL; 4])],
    ),
    (
        "Key Locker",
        &[(0x7, Some(0), [0, 0, 1 << 23, 0]), (0x19, None, [ALL; 4])],
    ),
    (
        "PASID",
        &[
            (0x7, Some(0), [0, 0, 1 << 29, 0]),
            (0xd, Some(1), [0, 0, 1 << 10, 0]),
            (0xd, Some(10), [ALL; 4]),
        ],
    ),
    (
        "APX",
        &[
            (0x7, Some(1), [0, 0, 0, 1 << 21]),
            (0xd, Some(0), [1 << 19, 0, 0, 0]),
            (0xd, Some(19), [ALL; 4]),
            (0x29, None, [ALL; 4]),
        ],
    ),
    // The counters are not saved. RDPRU reads them.
    (
        "APERF, MPERF",
        &[
            (0x6, None, [0, 0, 1 << 0, 0]),
            (0x8000_0008, None, [0, 1 << 4, 0, bits(16, 31)]),
        ],
    ),
    // `DEBUG_INTERFACE` (0xC80) controls the debugging of the processor itself. That is for
    // the owner of the host.
    ("SDBG", &[(0x1, None, [0, 0, 1 << 11, 0])]),
    // KVM does not list the MSRs. They only describe CPUs that are older than Zen.
    ("OSVW", &[(0x8000_0001, None, [0, 0, 1 << 9, 0])]),
    // The key stays in the CPU.
    (
        "memory encryption",
        &[(0x8000_001f, None, [ALL; 4]), (0x8000_0023, None, [ALL; 4])],
    ),
    // Only on AMD, see [`hidden_on_amd`].
    (
        "ARCH_CAPABILITIES",
        &[(0x7, Some(0), [0, 0, 0, LEAF7_EDX_ARCH_CAPABILITIES])],
    ),
    // From here, the features of AMD need MSRs or bits of `HWCR` that nobody has checked.
    (
        "IBS",
        &[
            (0x8000_0001, None, [0, 0, 1 << 10, 0]),
            (0x8000_001b, None, [ALL; 4]),
        ],
    ),
    (
        "LWP",
        &[
            (0x8000_0001, None, [0, 0, 1 << 15, 0]),
            (0x8000_001c, None, [ALL; 4]),
        ],
    ),
    // The counters outside of a core, the performance TSC, and precise events.
    (
        "other performance counters",
        &[
            (0x8000_0001, None, [0, 0, 1 << 24 | bits(27, 28), 0]),
            (0x8000_0008, None, [0, 1 << 1, bits(16, 17), 0]),
            (0x8000_0021, None, [1 << 12, 0, 0, 0]),
            (0x8000_0022, None, [0, bits(10, 15), 0, 0]),
        ],
    ),
    (
        "breakpoint extensions",
        &[(0x8000_0001, None, [0, 0, 1 << 26 | 1 << 30, 0])],
    ),
    ("PrefetchCtlMsr", &[(0x8000_0021, None, [1 << 13, 0, 0, 0])]),
    ("CpuidUserDis", &[(0x8000_0021, None, [1 << 17, 0, 0, 0])]),
    (
        "FP512_DOWNGRADE",
        &[(0x8000_0021, None, [1 << 21, 0, 0, 0])],
    ),
    ("SRSO_MSR_FIX", &[(0x8000_0021, None, [1 << 31, 0, 0, 0])]),
    // The ignored bits of an address are not checked.
    (
        "UpperAddressIgnore",
        &[(0x8000_0021, None, [1 << 7, 0, 0, 0])],
    ),
    // They act on the return stack and the TLBs of the CPU, together with the hypervisor.
    (
        "ERAPS",
        &[(0x8000_0021, None, [1 << 24, bits(16, 23), 0, 0])],
    ),
    (
        "INVLPGB",
        &[(0x8000_0008, None, [0, 1 << 3 | 1 << 21, 0, bits(0, 15)])],
    ),
    // The guest neither manages the power and the errors of the host, nor its microcode.
    (
        "power management",
        &[
            (0x8000_0007, None, [0, 0, 0, bits(0, 7) | bits(9, 14)]),
            (0x8000_0008, None, [0, 1 << 27, 0, 0]),
        ],
    ),
    // Recovery from errors that the CPU cannot correct. The manual describes `MCA_INTR_CFG`
    // (0xC0000410) for the interrupts of such errors, which is not saved.
    ("SUCCOR", &[(0x8000_0007, None, [0, 1 << 1, 0, 0])]),
    ("ScalableMca", &[(0x8000_0007, None, [0, 1 << 3, 0, 0])]),
    (
        "size of the microcode",
        &[(0x8000_0021, None, [0, bits(0, 15), 0, 0])],
    ),
    // Which of them a guest can use under KVM is not checked.
    ("MONITORX", &[(0x8000_0001, None, [0, 0, 1 << 29, 0])]),
    ("MCOMMIT", &[(0x8000_0008, None, [0, 1 << 8, 0, 0])]),
    ("INT_WBINVD", &[(0x8000_0008, None, [0, 1 << 13, 0, 0])]),
    (
        "EferLmsleUnsupported",
        &[(0x8000_0008, None, [0, 1 << 20, 0, 0])],
    ),
    ("EPSF", &[(0x8000_0021, None, [1 << 18, 0, 0, 0])]),
    // They share the caches of the host.
    (
        "control and monitoring of caches",
        &[
            (0x7, Some(0), [0, 1 << 12 | 1 << 15, 0, 0]),
            (0xf, None, [ALL; 4]),
            (0x10, None, [ALL; 4]),
            (0x8000_0020, None, [ALL; 4]),
        ],
    ),
    // They need support in the VMM, which TiVisor does not have.
    (
        "KVM features for the VMM",
        &[(0x4000_0001, None, [bits(15, 17), 0, 0, 1 << 0])],
    ),
];

/// Features that Intel guests see, but not those of AMD. Windows is known to stop when it
/// sees `ARCH_CAPABILITIES` there.
fn hidden_on_amd(function: u32, index: u32) -> [u32; 4] {
    match (function, index) {
        (0x7, 0) => [0, 0, 0, LEAF7_EDX_ARCH_CAPABILITIES],
        _ => [0; 4],
    }
}

/// Bits in the CPUID of KVM that the guest does not see.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HiddenFeature {
    /// Leaf and subleaf.
    pub leaf: (u32, u32),
    /// Name of the register.
    pub register: &'static str,
    /// The bits, or the value if the whole leaf is hidden.
    pub bits: u32,
    /// Name of the feature that is hidden on purpose. `None` if the bits are new to TiVisor.
    pub name: Option<&'static str>,
}

impl HiddenFeature {
    /// Whether the feature is hidden on purpose.
    pub fn is_known(&self) -> bool {
        self.name.is_some()
    }
}

impl fmt::Display for HiddenFeature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            leaf: (leaf, subleaf),
            register,
            bits,
            name,
        } = self;
        write!(f, "CPUID {leaf:#x}.{subleaf:#x} {register}: {bits:#010x}")?;
        match name {
            Some(name) => write!(f, " ({name})"),
            None => Ok(()),
        }
    }
}

/// What the guest does not see, for the operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HiddenFeatures(pub Vec<HiddenFeature>);

impl HiddenFeatures {
    /// Those that are new to TiVisor.
    pub fn unknown(&self) -> impl Iterator<Item = &HiddenFeature> {
        self.0.iter().filter(|feature| !feature.is_known())
    }
}

impl fmt::Display for HiddenFeatures {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let known = self.0.iter().filter(|feature| feature.is_known());
        write_list(f, "CPU features that TiVisor hides from guests:", known)?;
        let title = "CPU features that this version of TiVisor does not know, also hidden:";
        write_list(f, title, self.unknown())
    }
}

fn write_list<'a>(
    f: &mut fmt::Formatter<'_>,
    title: &str,
    features: impl Iterator<Item = &'a HiddenFeature>,
) -> fmt::Result {
    writeln!(f, "{title}")?;
    let mut features = features.peekable();
    if features.peek().is_none() {
        writeln!(f, "  none")?;
    }
    features.try_for_each(|feature| writeln!(f, "  {feature}"))
}

/// Separates the hidden bits of a register by their names. The rest is new.
fn name(leaf: (u32, u32), register: usize, mut bits: u32) -> Vec<HiddenFeature> {
    let mut features = Vec::new();
    let mut add = |bits, name| {
        if bits != 0 {
            features.push(HiddenFeature {
                leaf,
                register: ["EAX", "EBX", "ECX", "EDX"][register],
                bits,
                name,
            });
        }
    };
    for (name, places) in HIDDEN {
        let places = places
            .iter()
            .filter(|(f, i, _)| *f == leaf.0 && i.is_none_or(|i| i == leaf.1));
        for (_, _, registers) in places {
            add(bits & registers[register], Some(*name));
            bits &= !registers[register];
        }
    }
    add(bits, None);
    features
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

/// The features of `supported` that the guest sees, and those that it does not see.
pub(super) fn split(supported: &CpuId) -> (Vec<kvm_cpuid_entry2>, HiddenFeatures) {
    let mut shown = Vec::new();
    let mut hidden = Vec::new();
    let is_amd = super::is_amd(supported);
    for e in supported.as_slice() {
        // These are calculated.
        if matches!(e.function, 0xb | 0x1f | 0x8000_0026) {
            continue;
        }
        let known = known(e.function, e.index);
        let on_amd = hidden_on_amd(e.function, e.index);
        let mut e = *e;
        let registers = [&mut e.eax, &mut e.ebx, &mut e.ecx, &mut e.edx];
        for (register, value) in registers.into_iter().enumerate() {
            let mut visible = known[register];
            if is_amd {
                visible &= !on_amd[register];
            }
            hidden.extend(name((e.function, e.index), register, *value & !visible));
            *value &= visible;
        }
        if known != [0; 4] {
            shown.push(e);
        }
    }
    adjust_sizes(&mut shown);
    (shown, HiddenFeatures(hidden))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A bit with two entries would have the wrong name, or not be hidden at all.
    #[test]
    fn each_bit_is_either_shown_or_has_one_name() {
        let mut named: Vec<((u32, u32), [u32; 4])> = Vec::new();
        for (name, places) in HIDDEN {
            for &(function, index, registers) in *places {
                let leaf = (function, index.unwrap_or(0));
                let shown = known(leaf.0, leaf.1);
                let others = named.iter().filter(|(other, _)| *other == leaf);
                let others = others.fold([0; 4], |all: [u32; 4], (_, registers)| {
                    std::array::from_fn(|i| all[i] | registers[i])
                });
                for i in 0..4 {
                    let shown = shown[i] & !hidden_on_amd(leaf.0, leaf.1)[i];
                    assert_eq!(
                        registers[i] & (shown | others[i]),
                        0,
                        "{name} {leaf:x?} {i}"
                    );
                }
                named.push((leaf, registers));
            }
        }
    }
}
