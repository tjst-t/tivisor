//! CPUID of a vCPU (S-V1).
//!
//! The guest sees what KVM supports, except for features with state that a saved VM would
//! lose (S-L1, D-10, D-12):
//!
//! | Hidden | Where | Why |
//! |---|---|---|
//! | VMX | leaf 1 ECX 5 | Nested virtualization is off by default, and its state is not saved. |
//! | SVM | leaf 0x80000001 ECX 2, leaf 0x8000000A | As VMX. |
//! | Shadow stacks, indirect branch tracking (CET) | leaf 7 ECX 7 and EDX 20, leaf 7.1 EDX 18, leaves 0xD.11 and 0xD.12, leaf 0xD.1 ECX 11 and 12 | Not supported yet. The shadow stack pointer is not saved. |
//! | Last branch records (LBR) | leaf 1 ECX 15 (PDCM), leaf 7 EDX 19, leaf 0x1C, leaf 0xD.15, leaf 0xD.1 ECX 15 | KVM does not list the MSRs. It reads them as 0 when the CPU has been used by others, and drops what is written. |
//! | SGX | leaf 7 EBX 2, ECX 30 and EDX 1, leaf 0x12 | Nothing outside of an enclave can read its memory. |
//! | Memory encryption (SME, SEV) | leaf 0x8000001F | The key stays in the CPU. |
//!
//! PDCM announces `IA32_PERF_CAPABILITIES`, which has the format of the LBR. Without it,
//! guests also do not write performance counters in full width.
//!
//! The rest has no state, or its state is saved: `vcpu_state.rs` has XSAVE components (x87
//! to AVX-512, MPX, PKRU, AMX), and the table in `vcpu_state/msrs.rs` has the MSRs. That
//! table adds the MTRRs and the machine check banks, which KVM does not list, and leaves out
//! the MSRs of the features that are hidden here, which KVM lists and refuses to read.

use kvm_bindings::{CpuId, KVM_CPUID_FLAG_SIGNIFCANT_INDEX, kvm_cpuid_entry2};

use crate::topology::Topology;

const LEAF1_ECX_TSC_DEADLINE: u32 = 1 << 24;
const LEAF1_ECX_HYPERVISOR: u32 = 1 << 31;
const LEAF1_EDX_HTT: u32 = 1 << 28;
const LEAF1_EBX_THREADS_SHIFT: u32 = 16;
const LEAF7_EDX_ARCH_CAPABILITIES: u32 = 1 << 29;
const LEAF80000001_ECX_CMP_LEGACY: u32 = 1 << 1;

#[derive(Clone, Copy)]
enum Register {
    Ebx,
    Ecx,
    Edx,
}

/// Leaf, subleaf, register and bits of the features that the guest does not see.
const HIDDEN_BITS: [(u32, u32, Register, u32); 7] = [
    // VMX, PDCM.
    (0x1, 0, Register::Ecx, 1 << 5 | 1 << 15),
    // SGX.
    (0x7, 0, Register::Ebx, 1 << 2),
    // Shadow stacks, SGX launch control.
    (0x7, 0, Register::Ecx, 1 << 7 | 1 << 30),
    // SGX attestation, architectural LBR, indirect branch tracking.
    (0x7, 0, Register::Edx, 1 << 1 | 1 << 19 | 1 << 20),
    // Supervisor shadow stacks.
    (0x7, 1, Register::Edx, 1 << 18),
    // Supervisor components of XSAVE.
    (0xd, 1, Register::Ecx, HIDDEN_COMPONENTS),
    // SVM.
    (0x8000_0001, 0, Register::Ecx, 1 << 2),
];

/// XSAVE components: CET of user mode, CET of supervisor mode, architectural LBR.
const HIDDEN_COMPONENTS: u32 = 1 << 11 | 1 << 12 | 1 << 15;

/// Whether an entry only describes a feature that the guest does not see.
fn is_hidden(e: &kvm_cpuid_entry2) -> bool {
    match e.function {
        // SGX, architectural LBR, SVM, memory encryption.
        0x12 | 0x1c | 0x8000_000a | 0x8000_001f => true,
        0xd => e.index < 32 && HIDDEN_COMPONENTS & 1 << e.index != 0,
        _ => false,
    }
}

/// Removes the hidden features from an entry.
fn hide_bits(e: &mut kvm_cpuid_entry2) {
    for (function, index, register, bits) in HIDDEN_BITS {
        if (e.function, e.index) == (function, index) {
            let register = match register {
                Register::Ebx => &mut e.ebx,
                Register::Ecx => &mut e.ecx,
                Register::Edx => &mut e.edx,
            };
            *register &= !bits;
        }
    }
}

/// Builds the CPUID of one vCPU from what KVM supports.
///
/// The last cache level belongs to the package, the others to a core. Returns `None` if
/// the result has more entries than fit.
pub(crate) fn for_vcpu(
    supported: &CpuId,
    apic_id: u32,
    topology: &Topology,
    tsc_deadline: bool,
) -> Option<CpuId> {
    let threads = topology.threads_per_package();
    // Numbers of IDs. Some vCPUs may not exist.
    let ids_per_core = 1 << topology.thread_bits();
    let cores_per_package = 1 << topology.core_bits();
    let ids = 1 << topology.package_shift();
    let several = threads > 1;

    let leaf0 = supported.as_slice().iter().find(|e| e.function == 0);
    let is_amd = leaf0.is_some_and(is_amd_vendor);
    let max_leaf = leaf0.map_or(0, |e| e.eax);

    // Leaf 0xB is built below. The others are optional extensions of it, and a guest
    // that finds them empty uses leaf 0xB.
    let is_topology = |e: &kvm_cpuid_entry2| matches!(e.function, 0xb | 0x1f | 0x8000_0026);
    let entries = supported.as_slice().iter();
    let mut entries: Vec<_> = entries
        .filter(|e| !is_topology(e) && !is_hidden(e))
        .copied()
        .collect();
    if max_leaf >= 0xb {
        entries.extend(topology_leaf(apic_id, topology));
    }

    for e in &mut entries {
        hide_bits(e);
        match e.function {
            0x1 => {
                // The number of IDs in the package has 8 bits.
                let ids = ids.min(255);
                e.ebx = (e.ebx & 0xffff) | ids << LEAF1_EBX_THREADS_SHIFT | apic_id << 24;
                e.ecx |= LEAF1_ECX_HYPERVISOR;
                // The bit only says that the number above is valid.
                set(&mut e.edx, LEAF1_EDX_HTT, several);
                // Kernels differ in whether they list this bit, so set it either way.
                set(&mut e.ecx, LEAF1_ECX_TSC_DEADLINE, tsc_deadline);
            }
            // Bits 26-31: core IDs in the package, minus 1. More than 64 do not fit. The
            // cache type 0 marks unused subleaves, whose bits are reserved.
            0x4 if e.eax & CACHE_TYPE != 0 => {
                let cores = (cores_per_package - 1u32).min(63);
                e.eax = with_sharing(e.eax & 0x03ff_ffff, ids_per_core, ids) | cores << 26;
            }
            0x4 => e.eax &= 0x3fff,
            // Windows is known to stop when an AMD guest sees this bit.
            0x7 if e.index == 0 && is_amd => e.edx &= !LEAF7_EDX_ARCH_CAPABILITIES,
            // Together with the bit in leaf 1: the package has several logical CPUs.
            0x8000_0001 if is_amd => set(&mut e.ecx, LEAF80000001_ECX_CMP_LEGACY, several),
            // Bits 0-7: threads in the package, minus 1. Bits 12-15: width of their ID.
            0x8000_0008 if is_amd => {
                e.ecx = e.ecx & !0xf0ff | topology.package_shift() << 12 | (threads - 1);
            }
            0x8000_001d if is_amd => e.eax = with_sharing(e.eax, ids_per_core, ids),
            0x8000_001e if is_amd => {
                e.eax = apic_id;
                // The ID of the core in the package, and its threads, minus 1.
                let core = apic_id >> topology.thread_bits() & (cores_per_package - 1);
                e.ebx = (topology.threads_per_core() - 1) << 8 | core;
                // One node in each package.
                e.ecx = apic_id >> topology.package_shift();
            }
            _ => {}
        }
    }
    CpuId::from_entries(&entries).ok()
}

/// The type of a cache in leaves 4 and 0x8000001D. 0 ends the list.
const CACHE_TYPE: u32 = 0x1f;

/// Sets how many IDs share a cache, minus 1, in bits 14-25. Bits 5-7 are its level.
fn with_sharing(eax: u32, ids_per_core: u32, ids_per_package: u32) -> u32 {
    let sharing = match (eax & CACHE_TYPE, eax >> 5 & 0b111) {
        (0, _) => 0,
        (_, 0..3) => ids_per_core - 1,
        _ => ids_per_package - 1,
    };
    eax & !0x03ff_c000 | sharing << 14
}

fn set(register: &mut u32, bit: u32, on: bool) {
    if on {
        *register |= bit;
    } else {
        *register &= !bit;
    }
}

/// Leaf 0xB: how many bits of the ID to remove to get the ID of the next higher level,
/// and how many threads that level has.
fn topology_leaf(apic_id: u32, topology: &Topology) -> [kvm_cpuid_entry2; 3] {
    const THREAD: u32 = 1 << 8;
    const CORE: u32 = 2 << 8;
    let subleaf = |index, shift, threads, level_type| kvm_cpuid_entry2 {
        function: 0xb,
        index,
        flags: KVM_CPUID_FLAG_SIGNIFCANT_INDEX,
        eax: shift,
        ebx: threads,
        ecx: level_type | index,
        edx: apic_id,
        ..Default::default()
    };
    // Level type 0 ends the list.
    [
        subleaf(
            0,
            topology.thread_bits(),
            topology.threads_per_core(),
            THREAD,
        ),
        subleaf(
            1,
            topology.package_shift(),
            topology.threads_per_package(),
            CORE,
        ),
        subleaf(2, 0, 0, 0),
    ]
}

/// Number of guest physical address bits that the guest can use.
pub(crate) fn physical_address_bits(supported: &CpuId) -> u32 {
    let mut leaves = supported.as_slice().iter();
    leaves.find(|e| e.function == 0x8000_0008).map_or(36, |e| {
        let (all, mappable) = (e.eax & 0xff, e.eax >> 16 & 0xff);
        // KVM sets the second field when its page tables cover fewer bits than the
        // CPU has. Zero means that there is no such limit.
        if mappable == 0 {
            all
        } else {
            all.min(mappable)
        }
    })
}

fn is_amd_vendor(leaf0: &kvm_cpuid_entry2) -> bool {
    let vendor = [leaf0.ebx, leaf0.edx, leaf0.ecx].map(u32::to_le_bytes);
    vendor.as_flattened() == b"AuthenticAMD"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vendor_leaf(vendor: &[u8; 12]) -> kvm_cpuid_entry2 {
        let word = |i: usize| u32::from_le_bytes(vendor[i..i + 4].try_into().unwrap());
        kvm_cpuid_entry2 {
            eax: 0x1f,
            ebx: word(0),
            edx: word(4),
            ecx: word(8),
            ..Default::default()
        }
    }

    fn supported(vendor: &[u8; 12]) -> CpuId {
        let leaf = |function| kvm_cpuid_entry2 {
            function,
            eax: 0x5555_5555,
            ebx: 0x5555_5555,
            ecx: 0x5555_5555,
            edx: u32::MAX,
            ..Default::default()
        };
        CpuId::from_entries(&[
            vendor_leaf(vendor),
            leaf(0x1),
            leaf(0x4),
            leaf(0x7),
            leaf(0xb),
            leaf(0x1f),
            leaf(0x8000_0001),
            leaf(0x8000_0008),
            leaf(0x8000_001d),
            leaf(0x8000_001e),
            leaf(0x8000_0026),
        ])
        .unwrap()
    }

    fn get(cpuid: &CpuId, function: u32) -> kvm_cpuid_entry2 {
        *cpuid
            .as_slice()
            .iter()
            .find(|e| e.function == function)
            .unwrap()
    }

    #[test]
    fn apic_id_matches_in_every_leaf() {
        let cpuid = for_vcpu(
            &supported(b"AuthenticAMD"),
            0xfe,
            &Topology::one_package(255),
            false,
        )
        .unwrap();
        assert_eq!(get(&cpuid, 0x1).ebx >> 24, 0xfe);
        assert_eq!(get(&cpuid, 0xb).edx, 0xfe);
        assert_eq!(get(&cpuid, 0x8000_001e).eax, 0xfe);
        assert_eq!(get(&cpuid, 0x8000_001e).ebx, 0xfe);
    }

    #[test]
    fn topology_is_one_package_with_single_threaded_cores() {
        let has = |cpuid: &CpuId, function| {
            let mut entries = cpuid.as_slice().iter();
            entries.any(|e| e.function == function)
        };
        // vCPUs, bits of the core ID, IDs in the package.
        for (vcpus, id_bits, ids) in [
            (1, 0, 1),
            (2, 1, 2),
            (3, 2, 4),
            (4, 2, 4),
            (5, 3, 8),
            (6, 3, 8),
            (65, 7, 128),
            (255, 8, 256),
        ] {
            for vendor in [b"GenuineIntel", b"AuthenticAMD"] {
                let cpuid =
                    for_vcpu(&supported(vendor), 0, &Topology::one_package(vcpus), true).unwrap();
                assert_eq!(get(&cpuid, 0x1).ebx >> 16, ids.min(255));
                assert_eq!(get(&cpuid, 0x1).edx >> 28 & 1, u32::from(vcpus > 1));
                let levels = cpuid.as_slice().iter().filter(|e| e.function == 0xb);
                let levels: Vec<_> = levels.map(|e| (e.index, e.eax, e.ebx, e.ecx)).collect();
                assert_eq!(
                    levels,
                    [(0, 0, 1, 0x100), (1, id_bits, vcpus, 0x201), (2, 0, 0, 2)]
                );
                assert!(!has(&cpuid, 0x1f) && !has(&cpuid, 0x8000_0026));
            }
            let amd = for_vcpu(
                &supported(b"AuthenticAMD"),
                0,
                &Topology::one_package(vcpus),
                true,
            )
            .unwrap();
            let bit = get(&amd, 0x8000_0001).ecx >> 1 & 1;
            assert_eq!(bit, u32::from(vcpus > 1));
            let sizes = get(&amd, 0x8000_0008).ecx & 0xf0ff;
            assert_eq!(sizes, id_bits << 12 | (vcpus - 1));
            assert_eq!(get(&amd, 0x8000_001e).ebx | get(&amd, 0x8000_001e).ecx, 0);
        }
    }

    #[test]
    fn packages_and_threads_are_visible() {
        let topology = Topology::new(2, 3, 2);
        // Thread 1 of core 2 of package 1.
        let id = topology.apic_id(11);
        assert_eq!(id, 0b1101);
        let cpuid = for_vcpu(&supported(b"AuthenticAMD"), id, &topology, true).unwrap();
        assert_eq!(get(&cpuid, 0x1).ebx >> 16, 13 << 8 | 8);
        let levels = cpuid.as_slice().iter().filter(|e| e.function == 0xb);
        let levels: Vec<_> = levels.map(|e| (e.eax, e.ebx, e.ecx, e.edx)).collect();
        assert_eq!(
            levels,
            [(1, 2, 0x100, 13), (3, 6, 0x201, 13), (0, 0, 2, 13)]
        );
        assert_eq!(get(&cpuid, 0x8000_0008).ecx & 0xf0ff, 3 << 12 | 5);
        let e = get(&cpuid, 0x8000_001e);
        assert_eq!((e.eax, e.ebx, e.ecx), (13, 1 << 8 | 2, 1));

        // Level 2 belongs to a core, and level 3 to a package.
        assert_eq!(with_sharing(0x43, 2, 8) >> 14, 1);
        assert_eq!(with_sharing(0x63, 2, 8) >> 14, 7);
    }

    #[test]
    fn only_the_last_cache_level_is_shared() {
        for (vendor, leaf) in [(b"GenuineIntel", 0x4), (b"AuthenticAMD", 0x8000_001d)] {
            let mut entries = vec![vendor_leaf(vendor)];
            // Data, instruction, level 2, level 3, end. All other bits are set.
            for (index, kind) in [0x21, 0x22, 0x43, 0x63, 0].into_iter().enumerate() {
                entries.push(kvm_cpuid_entry2 {
                    function: leaf,
                    index: index as u32,
                    eax: if kind == 0 { 0 } else { 0xffff_ff00 | kind },
                    ..Default::default()
                });
            }
            let supported = CpuId::from_entries(&entries).unwrap();
            for (vcpus, last_sharing, cores) in [(1, 0, 0), (6, 7, 7), (255, 255, 63)] {
                let cpuid = for_vcpu(&supported, 0, &Topology::one_package(vcpus), true).unwrap();
                let caches = cpuid.as_slice().iter().filter(|e| e.function == leaf);
                let caches: Vec<_> = caches.map(|e| e.eax).collect();
                let sharing: Vec<_> = caches.iter().map(|eax| eax >> 14 & 0xfff).collect();
                assert_eq!(sharing, [0, 0, 0, last_sharing, 0]);
                if leaf == 0x4 {
                    let ids: Vec<_> = caches.iter().map(|eax| eax >> 26).collect();
                    assert_eq!(ids, [cores, cores, cores, cores, 0]);
                }
            }
        }
    }

    #[test]
    fn leaf_0xb_is_absent_on_cpus_without_it() {
        let mut leaf0 = vendor_leaf(b"GenuineIntel");
        leaf0.eax = 0xa;
        let supported = CpuId::from_entries(&[leaf0]).unwrap();
        assert_eq!(
            for_vcpu(&supported, 0, &Topology::one_package(1), true)
                .unwrap()
                .as_slice()
                .len(),
            1
        );
    }

    #[test]
    fn hypervisor_and_tsc_deadline_bits() {
        let base = supported(b"GenuineIntel");
        let with = get(
            &for_vcpu(&base, 0, &Topology::one_package(1), true).unwrap(),
            0x1,
        )
        .ecx;
        let without = get(
            &for_vcpu(&base, 0, &Topology::one_package(1), false).unwrap(),
            0x1,
        )
        .ecx;
        assert_eq!(with & (1 << 31), 1 << 31);
        assert_eq!(with & (1 << 24), 1 << 24);
        assert_eq!(without & (1 << 31), 1 << 31);
        assert_eq!(without & (1 << 24), 0);
    }

    #[test]
    fn physical_address_bits_use_the_smaller_limit() {
        let bits = |eax| {
            let leaf = kvm_cpuid_entry2 {
                function: 0x8000_0008,
                eax,
                ..Default::default()
            };
            physical_address_bits(&CpuId::from_entries(&[leaf]).unwrap())
        };
        assert_eq!(bits(0x3034), 52);
        assert_eq!(bits(0x30_3034), 48);
        assert_eq!(bits(0x34_3027), 39);
    }

    #[test]
    fn arch_capabilities_is_hidden_only_on_amd() {
        let amd = for_vcpu(
            &supported(b"AuthenticAMD"),
            0,
            &Topology::one_package(1),
            false,
        )
        .unwrap();
        let intel = for_vcpu(
            &supported(b"GenuineIntel"),
            0,
            &Topology::one_package(1),
            false,
        )
        .unwrap();
        assert_eq!(get(&amd, 0x7).edx >> 29 & 1, 0);
        assert_eq!(get(&intel, 0x7).edx >> 29 & 1, 1);
    }

    /// Leaf, subleaf, EAX, EBX, ECX and EDX.
    type Leaf = (u32, u32, [u32; 4]);

    /// What the guest sees of `leaves` on a CPU of `vendor`.
    fn visible(vendor: &[u8; 12], leaves: &[Leaf]) -> Vec<Leaf> {
        let entry = |&(function, index, [eax, ebx, ecx, edx]): &Leaf| kvm_cpuid_entry2 {
            function,
            index,
            eax,
            ebx,
            ecx,
            edx,
            ..Default::default()
        };
        let entries: Vec<_> = [vendor_leaf(vendor)]
            .into_iter()
            .chain(leaves.iter().map(entry))
            .collect();
        let supported = CpuId::from_entries(&entries).unwrap();
        let cpuid = for_vcpu(&supported, 0, &Topology::one_package(1), true).unwrap();
        let shown = cpuid.as_slice().iter();
        shown
            .filter(|e| !matches!(e.function, 0 | 0xb))
            .map(|e| (e.function, e.index, [e.eax, e.ebx, e.ecx, e.edx]))
            .collect()
    }

    /// Based on what KVM lists on a Xeon, with every hidden feature added.
    #[test]
    fn intel_features_whose_state_is_not_saved_are_hidden() {
        let shown = visible(
            b"GenuineIntel",
            &[
                (0x1, 0, [0x5_0657, 0x1_0800, 0xf7fa_b223, 0x0f8b_fbff]),
                (0x7, 0, [1, 0xd19f_67ef, 0x4000_088c, 0xbc18_0402]),
                (0x7, 1, [0x10, 0, 0, 0x4_0010]),
                (0xa, 0, [0x0730_0404, 0, 0, 0x603]),
                (0xd, 0, [0x2ff, 0xa88, 0xa88, 0]),
                (0xd, 1, [0xf, 0xa08, 0x9900, 0]),
                (0xd, 9, [8, 0xa80, 0, 0]),
                (0xd, 11, [16, 0, 1, 0]),
                (0xd, 12, [24, 0, 1, 0]),
                (0xd, 15, [808, 0, 1, 0]),
                (0x12, 0, [3, 0, 0, 0x241f]),
                (0x12, 1, [0x36, 0, 0x2e7, 0]),
                (0x1c, 0, [0x4000_0007, 7, 7, 0]),
                (0x8000_0001, 0, [0, 0, 0x121, 0x2c10_0800]),
            ],
        );
        assert_eq!(
            shown,
            [
                (0x1, 0, [0x5_0657, 0x1_0800, 0xf7fa_3203, 0x0f8b_fbff]),
                (0x7, 0, [1, 0xd19f_67eb, 0x80c, 0xbc00_0400]),
                (0x7, 1, [0x10, 0, 0, 0x10]),
                (0xa, 0, [0x0730_0404, 0, 0, 0x603]),
                (0xd, 0, [0x2ff, 0xa88, 0xa88, 0]),
                (0xd, 1, [0xf, 0xa08, 0x100, 0]),
                (0xd, 9, [8, 0xa80, 0, 0]),
                (0x8000_0001, 0, [0, 0, 0x121, 0x2c10_0800]),
            ]
        );
    }

    /// No AMD machine was available. The values follow the public manual.
    #[test]
    fn amd_features_whose_state_is_not_saved_are_hidden() {
        let shown = visible(
            b"AuthenticAMD",
            &[
                (0x1, 0, [0xa0_0f11, 0x1_0800, 0xf6fa_3203, 0x078b_fbff]),
                (0x7, 0, [1, 0x219c_07a9, 0x40_0684, 0x10]),
                (0xd, 1, [0xf, 0x348, 0x1800, 0]),
                (0xd, 9, [8, 0x980, 0, 0]),
                (0xd, 11, [16, 0, 1, 0]),
                (0xd, 12, [24, 0, 1, 0]),
                (0x8000_0001, 0, [0xa0_0f11, 0, 0x0040_03f7, 0x2fd3_fbff]),
                (0x8000_000a, 0, [1, 8, 0, 0x101_9cff]),
                (0x8000_001f, 0, [0x1_780f, 0x173, 0x1fd, 1]),
                (0x8000_0021, 0, [0x45, 0, 0, 0]),
            ],
        );
        assert_eq!(
            shown,
            [
                (0x1, 0, [0xa0_0f11, 0x1_0800, 0xf7fa_3203, 0x078b_fbff]),
                (0x7, 0, [1, 0x219c_07a9, 0x40_0604, 0x10]),
                (0xd, 1, [0xf, 0x348, 0, 0]),
                (0xd, 9, [8, 0x980, 0, 0]),
                (0x8000_0001, 0, [0xa0_0f11, 0, 0x0040_03f1, 0x2fd3_fbff]),
                (0x8000_0021, 0, [0x45, 0, 0, 0]),
            ]
        );
    }
}
