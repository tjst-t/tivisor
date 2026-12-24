//! CPUID of a vCPU (S-V1).

use kvm_bindings::{CpuId, KVM_CPUID_FLAG_SIGNIFCANT_INDEX, kvm_cpuid_entry2};

const LEAF1_ECX_TSC_DEADLINE: u32 = 1 << 24;
const LEAF1_ECX_HYPERVISOR: u32 = 1 << 31;
const LEAF1_EDX_HTT: u32 = 1 << 28;
const LEAF1_EBX_THREADS_SHIFT: u32 = 16;
const LEAF7_EDX_ARCH_CAPABILITIES: u32 = 1 << 29;
const LEAF80000001_ECX_CMP_LEGACY: u32 = 1 << 1;

/// Builds the CPUID of one vCPU from what KVM supports.
///
/// Every vCPU is described as a processor package of its own, with one core and one
/// thread. That is correct for any set of APIC IDs. Returns `None` if the result has
/// more entries than fit.
pub(crate) fn for_vcpu(supported: &CpuId, apic_id: u32, tsc_deadline: bool) -> Option<CpuId> {
    let leaf0 = supported.as_slice().iter().find(|e| e.function == 0);
    let is_amd = leaf0.is_some_and(is_amd_vendor);
    let max_leaf = leaf0.map_or(0, |e| e.eax);

    // Leaf 0xB is built below. The others are optional extensions of it, and a guest
    // that finds them empty uses leaf 0xB.
    let is_topology = |e: &kvm_cpuid_entry2| matches!(e.function, 0xb | 0x1f | 0x8000_0026);
    let entries = supported.as_slice().iter();
    let mut entries: Vec<_> = entries.filter(|e| !is_topology(e)).copied().collect();
    if max_leaf >= 0xb {
        entries.extend(topology_leaf(apic_id));
    }

    for e in &mut entries {
        match e.function {
            0x1 => {
                // The ID has 8 bits here. Larger ones are read from leaf 0xB.
                e.ebx = (e.ebx & 0xffff) | 1 << LEAF1_EBX_THREADS_SHIFT | (apic_id << 24);
                e.ecx |= LEAF1_ECX_HYPERVISOR;
                e.edx &= !LEAF1_EDX_HTT;
                // Kernels differ in whether they list this bit, so set it either way.
                if tsc_deadline {
                    e.ecx |= LEAF1_ECX_TSC_DEADLINE;
                } else {
                    e.ecx &= !LEAF1_ECX_TSC_DEADLINE;
                }
            }
            // Bits 14-25: threads that share the cache, minus 1. Bits 26-31: cores in
            // the package, minus 1. Both are reserved in unused subleaves.
            0x4 => e.eax &= 0x3fff,
            // Windows is known to stop when an AMD guest sees this bit.
            0x7 if e.index == 0 && is_amd => e.edx &= !LEAF7_EDX_ARCH_CAPABILITIES,
            0x8000_0001 if is_amd => e.ecx &= !LEAF80000001_ECX_CMP_LEGACY,
            // Bits 0-7: threads in the package, minus 1. Bits 12-15: width of their ID.
            0x8000_0008 if is_amd => e.ecx &= !0xf0ff,
            0x8000_001d if is_amd => e.eax &= !0x03ff_c000,
            0x8000_001e if is_amd => {
                e.eax = apic_id;
                // Core 0 with one thread, in node 0 of one node.
                e.ebx = 0;
                e.ecx = 0;
            }
            _ => {}
        }
    }
    CpuId::from_entries(&entries).ok()
}

/// Leaf 0xB for one thread in one core: no bit of the ID selects a thread or a core.
fn topology_leaf(apic_id: u32) -> [kvm_cpuid_entry2; 3] {
    const THREAD: u32 = 1 << 8;
    const CORE: u32 = 2 << 8;
    let subleaf = |index, threads, level_type| kvm_cpuid_entry2 {
        function: 0xb,
        index,
        flags: KVM_CPUID_FLAG_SIGNIFCANT_INDEX,
        eax: 0,
        ebx: threads,
        ecx: level_type | index,
        edx: apic_id,
        ..Default::default()
    };
    // Level type 0 ends the list.
    [subleaf(0, 1, THREAD), subleaf(1, 1, CORE), subleaf(2, 0, 0)]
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
        let cpuid = for_vcpu(&supported(b"AuthenticAMD"), 0x123, false).unwrap();
        assert_eq!(get(&cpuid, 0x1).ebx, 0x2301_5555);
        assert_eq!(get(&cpuid, 0xb).edx, 0x123);
        assert_eq!(get(&cpuid, 0x8000_001e).eax, 0x123);
    }

    #[test]
    fn topology_is_one_thread_in_one_package() {
        let has = |cpuid: &CpuId, function| {
            let mut entries = cpuid.as_slice().iter();
            entries.any(|e| e.function == function)
        };
        for vendor in [b"GenuineIntel", b"AuthenticAMD"] {
            let cpuid = for_vcpu(&supported(vendor), 0, true).unwrap();
            assert_eq!(get(&cpuid, 0x1).ebx >> 16, 1);
            assert_eq!(get(&cpuid, 0x1).edx & 1 << 28, 0);
            assert_eq!(get(&cpuid, 0x4).eax >> 14, 0);
            let levels = cpuid.as_slice().iter().filter(|e| e.function == 0xb);
            let levels: Vec<_> = levels.map(|e| (e.index, e.eax, e.ebx, e.ecx)).collect();
            assert_eq!(levels, [(0, 0, 1, 0x100), (1, 0, 1, 0x201), (2, 0, 0, 2)]);
            assert!(!has(&cpuid, 0x1f) && !has(&cpuid, 0x8000_0026));
        }
        let amd = for_vcpu(&supported(b"AuthenticAMD"), 0, true).unwrap();
        assert_eq!(get(&amd, 0x8000_0001).ecx & 2, 0);
        assert_eq!(get(&amd, 0x8000_0008).ecx & 0xf0ff, 0);
        assert_eq!(get(&amd, 0x8000_001d).eax >> 14 & 0xfff, 0);
        assert_eq!(get(&amd, 0x8000_001e).ebx | get(&amd, 0x8000_001e).ecx, 0);
    }

    #[test]
    fn leaf_0xb_is_absent_on_cpus_without_it() {
        let mut leaf0 = vendor_leaf(b"GenuineIntel");
        leaf0.eax = 0xa;
        let supported = CpuId::from_entries(&[leaf0]).unwrap();
        assert_eq!(for_vcpu(&supported, 0, true).unwrap().as_slice().len(), 1);
    }

    #[test]
    fn hypervisor_and_tsc_deadline_bits() {
        let base = supported(b"GenuineIntel");
        let with = get(&for_vcpu(&base, 0, true).unwrap(), 0x1).ecx;
        let without = get(&for_vcpu(&base, 0, false).unwrap(), 0x1).ecx;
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
        let amd = for_vcpu(&supported(b"AuthenticAMD"), 0, false).unwrap();
        let intel = for_vcpu(&supported(b"GenuineIntel"), 0, false).unwrap();
        assert_eq!(get(&amd, 0x7).edx, !(1 << 29));
        assert_eq!(get(&intel, 0x7).edx, u32::MAX);
    }
}
