//! CPUID of a vCPU (S-V1).

use kvm_bindings::{CpuId, kvm_cpuid_entry2};

const LEAF1_ECX_TSC_DEADLINE: u32 = 1 << 24;
const LEAF1_ECX_HYPERVISOR: u32 = 1 << 31;
const LEAF7_EDX_ARCH_CAPABILITIES: u32 = 1 << 29;

/// Builds the CPUID of one vCPU from what KVM supports.
///
/// Topology fields other than the APIC ID still hold the values that KVM
/// reported, which describe the host.
pub(crate) fn for_vcpu(supported: &CpuId, apic_id: u32, tsc_deadline: bool) -> CpuId {
    let mut cpuid = supported.clone();
    let is_amd = cpuid
        .as_slice()
        .iter()
        .any(|e| e.function == 0 && is_amd_vendor(e));

    for e in cpuid.as_mut_slice() {
        match e.function {
            0x1 => {
                // The field has 8 bits. Larger IDs are read from leaf 0xB.
                e.ebx = (e.ebx & 0x00ff_ffff) | (apic_id << 24);
                e.ecx |= LEAF1_ECX_HYPERVISOR;
                // Kernels differ in whether they list this bit, so set it either way.
                if tsc_deadline {
                    e.ecx |= LEAF1_ECX_TSC_DEADLINE;
                } else {
                    e.ecx &= !LEAF1_ECX_TSC_DEADLINE;
                }
            }
            // Windows is known to stop when an AMD guest sees this bit.
            0x7 if e.index == 0 && is_amd => e.edx &= !LEAF7_EDX_ARCH_CAPABILITIES,
            0xb | 0x1f => e.edx = apic_id,
            0x8000_001e if is_amd => e.eax = apic_id,
            _ => {}
        }
    }
    cpuid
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
            leaf(0x7),
            leaf(0xb),
            leaf(0x1f),
            leaf(0x8000_001e),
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
        let cpuid = for_vcpu(&supported(b"AuthenticAMD"), 0x123, false);
        assert_eq!(get(&cpuid, 0x1).ebx, 0x2355_5555);
        assert_eq!(get(&cpuid, 0xb).edx, 0x123);
        assert_eq!(get(&cpuid, 0x1f).edx, 0x123);
        assert_eq!(get(&cpuid, 0x8000_001e).eax, 0x123);
    }

    #[test]
    fn hypervisor_and_tsc_deadline_bits() {
        let base = supported(b"GenuineIntel");
        let with = get(&for_vcpu(&base, 0, true), 0x1).ecx;
        let without = get(&for_vcpu(&base, 0, false), 0x1).ecx;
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
        let amd = for_vcpu(&supported(b"AuthenticAMD"), 0, false);
        let intel = for_vcpu(&supported(b"GenuineIntel"), 0, false);
        assert_eq!(get(&amd, 0x7).edx, !(1 << 29));
        assert_eq!(get(&intel, 0x7).edx, u32::MAX);
    }
}
