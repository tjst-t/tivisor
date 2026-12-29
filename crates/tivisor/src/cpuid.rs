//! CPUID of a vCPU (S-V1).
//!
//! `features.rs` decides which features the guest sees. This file adapts the rest to the
//! topology. `saved.rs` compares the CPUID of a saved VM with that of this host.

mod features;
mod saved;

#[cfg(test)]
pub(crate) use features::shown;
pub use features::{HiddenFeature, HiddenFeatures};
pub use saved::CpuidMismatch;
#[cfg(test)]
pub(crate) use saved::may_grow;
pub(crate) use saved::{check_kept, check_saved};

use kvm_bindings::{CpuId, KVM_CPUID_FLAG_SIGNIFCANT_INDEX, kvm_cpuid_entry2};

use crate::address_map::MAX_ADDRESS_BITS;
use crate::topology::Topology;

const LEAF1_ECX_TSC_DEADLINE: u32 = 1 << 24;
const LEAF1_ECX_HYPERVISOR: u32 = 1 << 31;
const LEAF1_EDX_HTT: u32 = 1 << 28;
const LEAF1_EBX_THREADS_SHIFT: u32 = 16;
const LEAF80000001_EDX_1_GIB_PAGES: u32 = 1 << 26;
const LEAF80000001_ECX_CMP_LEGACY: u32 = 1 << 1;

/// What KVM supports and the guest does not see.
pub(crate) fn hidden_features(supported: &CpuId) -> HiddenFeatures {
    features::split(supported).1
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
    let is_amd = is_amd(supported);
    let max_leaf = leaf0.map_or(0, |e| e.eax);

    let (mut entries, _) = features::split(supported);
    // Leaves 0x1F and 0x80000026 are optional extensions of this one, and a guest that does
    // not find them uses it.
    if max_leaf >= 0xb {
        entries.extend(topology_leaf(apic_id, topology));
    }

    for e in &mut entries {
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

/// Number of guest physical address bits for a VM that starts from UEFI firmware (S-F4).
///
/// The address layout depends on it ([`AddressMap::uefi`]). The guest must find the same number
/// in its CPUID ([`tell_uefi_address_bits`]). `cpuid` is what KVM supports or what the guest sees,
/// which makes no difference.
///
/// `None` if the CPU does not tell how many it has. There is then no field for the guest either.
///
/// [`AddressMap::uefi`]: crate::address_map::AddressMap::uefi
pub(crate) fn uefi_address_bits(cpuid: &CpuId) -> Option<u32> {
    /// The firmware does not use more if it cannot have 1 GiB pages.
    const MAX_WITHOUT_1_GIB_PAGES: u32 = 40;

    let find = |function| cpuid.as_slice().iter().find(|e| e.function == function);
    find(0x8000_0008)?;
    let leaf = find(0x8000_0001);
    let max = if leaf.is_some_and(|e| e.edx & LEAF80000001_EDX_1_GIB_PAGES != 0) {
        MAX_ADDRESS_BITS
    } else {
        MAX_WITHOUT_1_GIB_PAGES
    };
    Some(physical_address_bits(cpuid).min(max))
}

/// Writes the result of [`uefi_address_bits`] where the firmware looks for it: in bits 16-23 of
/// EAX of leaf 0x80000008, the number of bits for the guest. The number of the CPU stays.
pub(crate) fn tell_uefi_address_bits(cpuid: &mut CpuId) {
    let bits = uefi_address_bits(cpuid);
    let mut leaves = cpuid.as_mut_slice().iter_mut();
    if let (Some(bits), Some(leaf)) = (bits, leaves.find(|e| e.function == 0x8000_0008)) {
        leaf.eax = leaf.eax & !0xff_0000 | bits << 16;
    }
}

/// What [`tell_uefi_address_bits`] has written. `None` if something else is there.
pub(crate) fn told_uefi_address_bits(cpuid: &CpuId) -> Option<u32> {
    let leaf = cpuid
        .as_slice()
        .iter()
        .find(|e| e.function == 0x8000_0008)?;
    uefi_address_bits(cpuid).filter(|bits| leaf.eax >> 16 & 0xff == *bits)
}

fn is_amd(supported: &CpuId) -> bool {
    let leaf0 = supported.as_slice().iter().find(|e| e.function == 0);
    leaf0.is_some_and(|e| {
        let vendor = [e.ebx, e.edx, e.ecx].map(u32::to_le_bytes);
        vendor.as_flattened() == b"AuthenticAMD"
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::address_map::AddressMap;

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

    /// The CPUID of a host that has everything that a guest sees in version 0.1.0, besides the vendor
    /// and the caches. The registers with features have the bits for exactly these.
    ///
    /// Numbers that a later version could limit, such as the highest leaf, are larger than what the
    /// guest sees needs. Otherwise a new limit would change nothing here, but refuse guests that were
    /// saved on such a host. The leaves 0x1f and 0x80000026 are here because the guest must not see them.
    ///
    /// **After a release, nobody may change these values or those of [`OLD_HOST`]:** the results for
    /// them are compared with those of the release. Only add what a later version shows. If a guest of
    /// the release could not be restored then, a test fails.
    const HOST: &[(u32, u32, [u32; 4])] = &[
        (0x1, 0, [0x000a_0f11, 0xffff_ffff, 0xfffa_320b, 0x1f8b_fbff]),
        (0x2, 0, [0x00fe_ff01, 0xf0, 0x11, 0x22]),
        (0x6, 0, [0x4, 0x0, 0x0, 0x0]),
        (0x7, 0, [0x9, 0xfdbf_6ffb, 0x1b41_5f7f, 0xbc81_451c]),
        (0x7, 1, [0x848c_1cff, 0x0, 0x20, 0x0008_4430]),
        (0x7, 2, [0x0, 0x0, 0x0, 0xbf]),
        (0xa, 0, [0x0830_0805, 0x40, 0xf, 0x8604]),
        (0xb, 0, [0x55, 0x55, 0x0, 0x55]),
        (0xb, 1, [0x55, 0x55, 0x1, 0x55]),
        (0xb, 2, [0x55, 0x55, 0x2, 0x55]),
        (0xd, 0, [0x2ff, 0x340, 0xfff, 0x0]),
        (0xd, 1, [0xf, 0x240, 0x0, 0x0]),
        (0xd, 2, [0x100, 0x240, 0x0, 0x0]),
        (0xd, 3, [0x40, 0x3c0, 0x0, 0x0]),
        (0xd, 4, [0x40, 0x400, 0x0, 0x0]),
        (0xd, 5, [0x40, 0x440, 0x0, 0x0]),
        (0xd, 6, [0x200, 0x480, 0x0, 0x0]),
        (0xd, 7, [0x400, 0x680, 0x0, 0x0]),
        (0xd, 9, [0x8, 0xa80, 0x0, 0x0]),
        (0x15, 0, [0x2, 0xa8, 0x016e_3600, 0x1]),
        (0x16, 0, [0xc80, 0xfa0, 0x64, 0x1]),
        (0x1f, 0, [0x1, 0x2, 0x100, 0x55]),
        (0x1f, 1, [0x4, 0x10, 0x201, 0x55]),
        (0x1f, 2, [0x0, 0x0, 0x2, 0x55]),
        (0x24, 0, [0x0, 0x0007_0002, 0x0, 0x0]),
        (
            0x4000_0000,
            0,
            [0x4000_0001, 0x4b4d_564b, 0x564b_4d56, 0x4d],
        ),
        (0x4000_0001, 0, [0x0100_7efb, 0x0, 0x0, 0x0]),
        (0x8000_0000, 0, [0x8000_0040, 0x1, 0x2, 0x3]),
        (
            0x8000_0001,
            0,
            [0x00a2_0f12, 0x2000_0000, 0x00e3_09f3, 0xefd3_fbff],
        ),
        (
            0x8000_0002,
            0,
            [0x2044_4d41, 0x202c_6e49, 0x205a_4853, 0x3230_3232],
        ),
        (
            0x8000_0003,
            0,
            [0x3131_3131, 0x3232_3232, 0x3333_3333, 0x3434_3434],
        ),
        (
            0x8000_0004,
            0,
            [0x4141_4141, 0x4242_4242, 0x4343_4343, 0x0044_4444],
        ),
        (
            0x8000_0005,
            0,
            [0xff48_ff40, 0xff48_ff41, 0x2008_0140, 0x2008_0141],
        ),
        (
            0x8000_0006,
            0,
            [0x5c00_2200, 0x6800_4200, 0x0200_6140, 0x0100_9140],
        ),
        (0x8000_0007, 0, [0x0, 0x1, 0x0, 0x100]),
        (0x8000_0008, 0, [0x3034, 0x770f_d205, 0xffff_ffff, 0x0]),
        (0x8000_0019, 0, [0xf048_f040, 0xf040_0000, 0x0, 0x0]),
        (0x8000_001a, 0, [0x6, 0x0, 0x0, 0x0]),
        (0x8000_001e, 0, [0x55, 0x55, 0x55, 0x55]),
        (0x8000_0021, 0, [0x7898_cf67, 0x0, 0x6, 0x0]),
        (0x8000_0022, 0, [0x1, 0xf, 0x0, 0x0]),
        (0x8000_0026, 0, [0x1, 0x2, 0x100, 0x55]),
        (0x8000_0026, 1, [0x4, 0x10, 0x201, 0x55]),
        (0x8000_0026, 2, [0x0, 0x0, 0x2, 0x55]),
    ];

    /// Where a host with fewer features differs from [`HOST`]. It shows what TiVisor adds itself, and
    /// what it does if something is missing.
    const OLD_HOST: &[(u32, u32, [u32; 4])] = &[
        // Without the hypervisor, the TSC deadline timer and several threads, which TiVisor decides.
        (0x1, 0, [0x000a_0f11, 0xffff_ffff, 0x7efa_320b, 0x0f8b_fbff]),
        // Without the bits that a restored guest must find as they were.
        (0x7, 0, [0x9, 0xfdbf_4fbb, 0x1b41_5f7f, 0xbc81_451c]),
        // Only x87 and SSE, which have no leaves of their own.
        (0xd, 0, [0x3, 0x240, 0x240, 0x0]),
        // The frequency is not known.
        (0x15, 0, [0x2, 0xa8, 0x0, 0x0]),
        (0x8000_0000, 0, [0x8000_0022, 0x1, 0x2, 0x3]),
        // Without 1 GiB pages, and the bit for several threads of AMD.
        (
            0x8000_0001,
            0,
            [0x00a2_0f12, 0x2000_0000, 0x00e3_09f1, 0xebd3_fbff],
        ),
        // KVM can map less than the CPU has.
        (0x8000_0008, 0, [0x0030_3034, 0x770f_d205, 0xffff_ffff, 0x0]),
        (0x8000_0021, 0, [0x7898_8d64, 0x0, 0x6, 0x0]),
    ];

    /// The highest basic leaf of [`OLD_HOST`] is 0x15, and there are no XSAVE components.
    fn is_on_old_host(leaf: u32, index: u32) -> bool {
        !matches!(
            (leaf, index),
            (0xd, 2..) | (0x16 | 0x1f | 0x24 | 0x8000_0026, _)
        )
    }

    fn host(vendor: &[u8; 12], is_old: bool) -> CpuId {
        let entry = |function, index, [eax, ebx, ecx, edx]: [u32; 4]| {
            let has_index = matches!(
                function,
                0x4 | 0x7 | 0xb | 0xd | 0x1f | 0x24 | 0x8000_001d | 0x8000_0026
            );
            kvm_cpuid_entry2 {
                function,
                index,
                flags: u32::from(has_index) * KVM_CPUID_FLAG_SIGNIFCANT_INDEX,
                eax,
                ebx,
                ecx,
                edx,
                ..Default::default()
            }
        };
        let mut leaves = vec![kvm_cpuid_entry2 {
            eax: if is_old { 0x15 } else { 0x40 },
            ..vendor_leaf(vendor)
        }];
        // Data, instructions, level 2, level 3, level 4 on the new host, and the end.
        let kinds = [0x121, 0x122, 0x143, 0x163, 0x183, 0].into_iter();
        let kinds = kinds.filter(|kind| !is_old || *kind != 0x183);
        for (index, kind) in (0..).zip(kinds) {
            // Also for the end, where the guest does not see these bits.
            let eax = 0xfc00_0000 | kind;
            for leaf in [0x4, 0x8000_001d] {
                // On the old host, 4 threads share each cache, and there are 8 cores.
                let sharing = if is_old && kind != 0 {
                    3 << 14 | 7 << 26
                } else {
                    0
                };
                let eax = if is_old { kind | sharing } else { eax };
                leaves.push(entry(leaf, index, [eax, 0x01c0_003f, 0x3f + index, index]));
            }
        }
        for &(leaf, index, values) in HOST {
            if is_old && !is_on_old_host(leaf, index) {
                continue;
            }
            let mut others = OLD_HOST.iter().filter(|_| is_old);
            let other = others.find(|(l, i, _)| (*l, *i) == (leaf, index));
            leaves.push(entry(
                leaf,
                index,
                other.map_or(values, |(_, _, other)| *other),
            ));
        }
        CpuId::from_entries(&leaves).unwrap()
    }

    /// Without this, nothing would notice that a restored VM finds another value.
    #[test]
    fn the_host_has_all_that_guests_see() {
        let host = host(b"GenuineIntel", false);
        for (function, index, shown) in shown(false) {
            let mut found = [0; 4];
            for e in host.as_slice() {
                if e.function == function && index.is_none_or(|index| index == e.index) {
                    let registers = [e.eax, e.ebx, e.ecx, e.edx];
                    found = std::array::from_fn(|i| found[i] | registers[i]);
                }
            }
            for i in 0..4 {
                let (found, shown) = (found[i] & shown[i], shown[i]);
                let is_right = match shown {
                    0 => true,
                    // A value, and not features.
                    u32::MAX => found != 0,
                    _ => found == shown,
                };
                assert!(
                    is_right,
                    "add {shown:#010x} of leaf {function:#x} {index:?}, register {i}, to HOST"
                );
            }
        }
    }

    /// The CPUID that guests get on [`HOST`] and [`OLD_HOST`]. A restored VM has to be offered the same,
    /// or more where this does no harm.
    ///
    /// Each line has the name of a case, a comma and one leaf. Cases can be added after a release, but
    /// none may be removed or get another name.
    pub(crate) fn calculated() -> Vec<String> {
        let one = (Topology::one_package(1), 0);
        let several = (Topology::new(2, 3, 2), 11);
        let most = (Topology::one_package(255), 254);
        let mut lines = Vec::new();
        for (vendor, is_old) in [
            (b"GenuineIntel", false),
            (b"AuthenticAMD", false),
            (b"GenuineIntel", true),
            (b"AuthenticAMD", true),
        ] {
            let supported = host(vendor, is_old);
            let vendor = std::str::from_utf8(vendor).unwrap();
            let host = if is_old { "old host" } else { "new host" };
            for (start, map, topologies) in [
                (
                    "UEFI",
                    AddressMap::uefi(1 << 30, 46),
                    &[one, several, most][..],
                ),
                // Only the widths of the addresses are different.
                (
                    "direct boot",
                    AddressMap::direct_boot(1 << 30, 46),
                    &[several],
                ),
            ] {
                let map = map.unwrap();
                for &(topology, vcpu) in topologies {
                    let id = topology.apic_id(vcpu);
                    let cpuid =
                        crate::vm::new_cpuid(&supported, true, id, &topology, &map).unwrap();
                    let vcpus = topology.vcpus();
                    for e in cpuid.as_slice() {
                        let registers = [e.eax, e.ebx, e.ecx, e.edx].map(|r| format!("{r:08x}"));
                        lines.push(format!(
                            "{vendor}, {host}, {start}, vCPU {vcpu} of {vcpus}, {:#010x}.{}: {} (flags {})",
                            e.function,
                            e.index,
                            registers.join(" "),
                            e.flags
                        ));
                    }
                }
            }
        }
        lines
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

    /// The table of S-F4: whether 1 GiB pages can be used, and the bits of the host.
    #[test]
    fn uefi_address_bits_have_the_limits_of_the_firmware() {
        const TIB: u64 = 1 << 40;
        const GIB: u64 = 1 << 30;
        let quarter_of_39 = (384 * GIB, 512 * GIB - 0x1_0000);
        // It would contain the hole of the AMD IOMMU, so it moves down.
        let quarter_of_40 = (512 * GIB, 768 * GIB);
        let quarter_of_46 = (48 * TIB, 64 * TIB - 0x1_0000);
        for (huge_pages, host_bits, bits, window) in [
            (true, 39, 39, quarter_of_39),
            (true, 40, 40, quarter_of_40),
            (true, 46, 46, quarter_of_46),
            (true, 48, 46, quarter_of_46),
            (true, 52, 46, quarter_of_46),
            (false, 39, 39, quarter_of_39),
            (false, 40, 40, quarter_of_40),
            (false, 46, 40, quarter_of_40),
            (false, 48, 40, quarter_of_40),
            (false, 52, 40, quarter_of_40),
        ] {
            // The CPU has these bits, or its page tables for guests have them.
            for eax in [0x3000 | host_bits, host_bits << 16 | 0x3034] {
                let leaf = |function, eax, edx| kvm_cpuid_entry2 {
                    function,
                    eax,
                    edx,
                    ..Default::default()
                };
                let features = if huge_pages { 1 << 26 } else { !(1 << 26) };
                let supported = CpuId::from_entries(&[
                    vendor_leaf(b"GenuineIntel"),
                    leaf(0x8000_0001, 0, features),
                    leaf(0x8000_0008, eax, 0),
                ])
                .unwrap();
                assert_eq!(
                    uefi_address_bits(&supported),
                    Some(bits),
                    "{huge_pages} {eax:#x}"
                );
                let map = AddressMap::uefi(4 * GIB, bits).unwrap();
                let range = map.pci_windows().memory_64.unwrap();
                assert_eq!((range.start(), range.end()), window);
                // The CPUID of the guest leads to the same result, before and after the field for
                // the guest contains it.
                let mut guest = for_vcpu(&supported, 0, &Topology::one_package(1), true).unwrap();
                assert_eq!(uefi_address_bits(&guest), Some(bits));
                tell_uefi_address_bits(&mut guest);
                assert_eq!(uefi_address_bits(&guest), Some(bits));
                // Nothing else changes.
                assert_eq!(get(&guest, 0x8000_0008).eax, eax & 0xffff | bits << 16);
            }
        }
        // Without the leaf for 1 GiB pages, there are none.
        let width = kvm_cpuid_entry2 {
            function: 0x8000_0008,
            eax: 46,
            ..Default::default()
        };
        assert_eq!(
            uefi_address_bits(&CpuId::from_entries(&[width]).unwrap()),
            Some(40)
        );
        // Without the leaf with the number, nothing is guessed.
        let features = kvm_cpuid_entry2 {
            function: 0x8000_0001,
            edx: u32::MAX,
            ..Default::default()
        };
        let mut without = CpuId::from_entries(&[features]).unwrap();
        assert_eq!(uefi_address_bits(&without), None);
        tell_uefi_address_bits(&mut without);
        assert_eq!(without.as_slice(), [features]);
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
                (0xd, 1, [0xf, 0xa08, 0, 0]),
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
                (0x8000_0001, 0, [0xa0_0f11, 0, 0x0040_01f1, 0x2fd3_fbff]),
                (0x8000_0021, 0, [0x45, 0, 0, 0]),
            ]
        );
    }

    /// Features of new CPUs, with registers that are not saved: leaf, subleaf, register
    /// (0 is EAX), bit.
    const UNKNOWN: [(u32, u32, usize, u32); 13] = [
        (0x1, 0, 2, 11),         // SDBG
        (0x7, 0, 2, 23),         // Key Locker
        (0x7, 0, 2, 29),         // PASID (ENQCMD)
        (0x7, 0, 2, 31),         // PKS
        (0x7, 0, 3, 5),          // user interrupts
        (0x7, 1, 0, 17),         // FRED
        (0x7, 1, 0, 22),         // HRESET
        (0x7, 1, 3, 21),         // APX
        (0xd, 0, 0, 19),         // XSAVE component of APX
        (0xd, 1, 2, 14),         // that of user interrupts
        (0x8000_0001, 0, 2, 10), // instruction-based sampling
        (0x8000_0007, 0, 1, 1),  // SUCCOR
        (0x8000_0022, 0, 0, 1),  // LBR of AMD
    ];

    #[test]
    fn features_of_new_cpus_are_hidden_until_somebody_has_checked_them() {
        // Every bit is set, also those that have no name yet.
        let all = [u32::MAX; 4];
        let mut leaves: Vec<_> = [
            0x1,
            0x8000_0001,
            0x8000_0007,
            0x8000_0008,
            0x8000_0021,
            0x8000_0022,
        ]
        .map(|leaf| (leaf, 0, all))
        .into();
        leaves.extend([(0x7, 0, all), (0x7, 1, all), (0x7, 2, all), (0x7, 3, all)]);
        leaves.extend([(0xd, 0, all), (0xd, 1, all), (0xd, 9, [8, 0xa80, 0, 0])]);
        leaves.extend([(0xd, 19, [128, 960, 0, 0]), (0xd, 62, [128, 0x340, 0, 0])]);
        let new = [
            0x14,
            0x19,
            0x20,
            0x23,
            0x29,
            0x4000_0002,
            0x8000_001b,
            0x8000_0030,
        ];
        leaves.extend(new.map(|leaf| (leaf, 0, all)));
        let shown = visible(b"GenuineIntel", &leaves);

        let get = |leaf, subleaf| shown.iter().find(|l| (l.0, l.1) == (leaf, subleaf));
        for (leaf, subleaf, register, bit) in UNKNOWN {
            let value = get(leaf, subleaf).unwrap().2[register];
            assert_eq!(value >> bit & 1, 0, "{leaf:#x}.{subleaf} {register} {bit}");
        }
        for (leaf, subleaf) in [(0x7, 3), (0xd, 19), (0xd, 62)] {
            assert_eq!(get(leaf, subleaf), None, "{leaf:#x}.{subleaf}");
        }
        for leaf in new {
            assert_eq!(get(leaf, 0), None, "{leaf:#x}");
        }
        // Numbers next to bits that are reserved or hidden.
        assert_eq!(get(0x8000_0008, 0).unwrap().2[2], 0xf0ff);
        assert_eq!(get(0x8000_0022, 0).unwrap().2[1], 0xf);
        // What depends on the rest: the last subleaf, and the size of the XSAVE data.
        assert_eq!(get(0x7, 0).unwrap().2[0], 2);
        assert_eq!(get(0xd, 0).unwrap().2[0..3], [0x2ff, u32::MAX, 0xa88]);
    }

    #[test]
    fn the_operator_can_see_what_is_hidden() {
        let entry = |function, index, eax, ecx| kvm_cpuid_entry2 {
            function,
            index,
            eax,
            ecx,
            ..Default::default()
        };
        // SSE3, VMX, SDBG and a bit without a name. Leaves with a known and with no name, and
        // without a value. Topology, which this file calculates.
        let entries = [
            entry(0x1, 0, 0, 1 | 1 << 5 | 1 << 11 | 1 << 16),
            entry(0x19, 0, 7, 0),
            entry(0x30, 0, 1, 0),
            entry(0x20, 0, 0, 0),
            entry(0x1f, 1, 7, 7),
        ];
        let hidden = hidden_features(&CpuId::from_entries(&entries).unwrap());
        let expected = [
            "CPU features that TiVisor hides from guests:",
            "  CPUID 0x1.0x0 ECX: 0x00000020 (VMX)",
            "  CPUID 0x1.0x0 ECX: 0x00000800 (SDBG)",
            "  CPUID 0x19.0x0 EAX: 0x00000007 (Key Locker)",
            "CPU features that this version of TiVisor does not know, also hidden:",
            "  CPUID 0x1.0x0 ECX: 0x00010000",
            "  CPUID 0x30.0x0 EAX: 0x00000001",
        ];
        assert_eq!(hidden.to_string().lines().collect::<Vec<_>>(), expected);

        let none = hidden_features(&CpuId::from_entries(&entries[..0]).unwrap());
        assert_eq!(none.to_string().matches("  none\n").count(), 2, "{none}");
    }

    #[test]
    fn hidden_bits_of_arch_capabilities_are_listed_on_amd() {
        let hidden = |vendor| {
            let leaf7 = kvm_cpuid_entry2 {
                function: 0x7,
                edx: 1 << 29,
                ..Default::default()
            };
            let cpuid = CpuId::from_entries(&[vendor_leaf(vendor), leaf7]).unwrap();
            hidden_features(&cpuid).0
        };
        assert_eq!(hidden(b"GenuineIntel"), []);
        let amd = HiddenFeature {
            leaf: (0x7, 0),
            register: "EDX",
            bits: 1 << 29,
            name: Some("ARCH_CAPABILITIES"),
        };
        assert_eq!(hidden(b"AuthenticAMD"), [amd]);
    }

    /// The additions to the instructions that compilers and libraries look for, and what
    /// protects the kernel of the guest: leaf, subleaf, register (0 is EAX), bits.
    #[test]
    fn features_that_guests_use_are_shown() {
        const INTEL: &[(u32, u32, usize, &[u32])] = &[
            // SSE3, PCLMULQDQ, SSSE3, FMA, CMPXCHG16B, PCID, SSE4.1, SSE4.2, x2APIC,
            // MOVBE, POPCNT, AES, XSAVE, AVX, F16C, RDRAND.
            (
                0x1,
                0,
                2,
                &[0, 1, 9, 12, 13, 17, 19, 20, 21, 22, 23, 25, 26, 28, 29, 30],
            ),
            // TSC, PAE, machine checks, APIC, SYSENTER, MTRR, PAT, CLFLUSH, FXSR, SSE2.
            (0x1, 0, 3, &[4, 6, 7, 8, 9, 11, 12, 14, 16, 19, 24, 26]),
            // FSGSBASE, TSC_ADJUST, BMI1, HLE, AVX2, SMEP, BMI2, ERMS, INVPCID, RTM,
            // AVX512F, AVX512DQ, RDSEED, ADX, SMAP, IFMA, CLFLUSHOPT, CLWB, AVX512CD, SHA,
            // AVX512BW, AVX512VL.
            (
                0x7,
                0,
                1,
                &[
                    0, 1, 3, 4, 5, 7, 8, 9, 10, 11, 16, 17, 18, 19, 20, 21, 23, 24, 28, 29, 30, 31,
                ],
            ),
            // VBMI, UMIP, PKU, WAITPKG, VBMI2, GFNI, VAES, VPCLMULQDQ, VNNI, BITALG,
            // VPOPCNTDQ, LA57, RDPID, bus lock detection, CLDEMOTE, MOVDIRI, MOVDIR64B.
            (
                0x7,
                0,
                2,
                &[1, 2, 3, 5, 6, 8, 9, 10, 11, 12, 14, 16, 22, 24, 25, 27, 28],
            ),
            // FSRM, MD_CLEAR, SERIALIZE, TSXLDTRK, AVX512_FP16, SPEC_CTRL, STIBP,
            // L1D_FLUSH, ARCH_CAPABILITIES, SSBD.
            (0x7, 0, 3, &[4, 10, 14, 16, 23, 26, 27, 28, 29, 31]),
            // SHA512, SM3, SM4, AVX-VNNI, AVX512_BF16, CMPCCXADD, fast strings, AVX-IFMA.
            (0x7, 1, 0, &[0, 1, 2, 4, 5, 7, 10, 11, 12, 23]),
            // AVX-VNNI-INT8, AVX-NE-CONVERT, AVX-VNNI-INT16, PREFETCHI, AVX10.
            (0x7, 1, 3, &[4, 5, 10, 14, 19]),
            // The bits of SPEC_CTRL.
            (0x7, 2, 3, &[0, 1, 2, 3, 4, 5]),
            // MONITOR_MITG_NO.
            (0x7, 2, 3, &[7]),
            // The timer of the LAPIC does not stop.
            (0x6, 0, 0, &[2]),
            (0xd, 1, 0, &[0, 1, 2, 3]),
            // LAHF, LZCNT, PREFETCHW. SYSCALL, NX, 1 GiB pages, RDTSCP, 64-bit mode.
            (0x8000_0001, 0, 2, &[0, 5, 8]),
            (0x8000_0001, 0, 3, &[11, 20, 26, 27, 29]),
            // The TSC has a constant rate.
            (0x8000_0007, 0, 3, &[8]),
        ];
        const AMD: &[(u32, u32, usize, &[u32])] = &[
            // CR8, LZCNT, SSE4A, misaligned SSE, TCE, topology, performance counters.
            (0x8000_0001, 0, 2, &[0, 4, 5, 6, 7, 8, 17, 22, 23]),
            // MMXEXT, FXSR_OPT.
            (0x8000_0001, 0, 3, &[11, 20, 22, 25, 26, 27, 29]),
            // CLZERO, XSAVEERPTR, WBNOINVD, IBPB, IBRS, STIBP, how to use them (16 to 19), SSBD,
            // VIRT_SSBD, SSB_NO, PSFD, BTC_NO, IBPB_RET.
            (
                0x8000_0008,
                0,
                1,
                &[0, 2, 9, 12, 14, 15, 16, 17, 18, 19, 24, 25, 26, 28, 29, 30],
            ),
            // Overflow of machine checks.
            (0x8000_0007, 0, 1, &[0]),
            // LFENCE, null selectors, automatic IBRS, fast string instructions, L2 TLBs,
            // PREFETCHI, AVX512_BMM, SBPB, SRSO.
            (
                0x8000_0021,
                0,
                0,
                &[0, 2, 5, 6, 8, 10, 11, 14, 15, 19, 20, 23, 27, 28, 29, 30],
            ),
            // TSA_SQ_NO, TSA_L1_NO.
            (0x8000_0021, 0, 2, &[1, 2]),
            (0x8000_0022, 0, 0, &[0]),
        ];
        for (vendor, features) in [
            (b"GenuineIntel", INTEL),
            (b"AuthenticAMD", INTEL),
            (b"AuthenticAMD", AMD),
        ] {
            for &(leaf, subleaf, register, bits) in features {
                let mut registers = [0; 4];
                registers[register] = bits.iter().fold(0, |all, bit| all | 1 << bit);
                let shown = visible(vendor, &[(leaf, subleaf, registers)]);
                let hidden = registers[register] & !shown[0].2[register];
                // Windows stops when it sees ARCH_CAPABILITIES there.
                let expected = match (vendor, (leaf, subleaf), register) {
                    (b"AuthenticAMD", (0x7, 0), 3) => 1 << 29,
                    _ => 0,
                };
                assert_eq!(hidden, expected, "{leaf:#x}.{subleaf} {register}");
            }
        }
    }
}
