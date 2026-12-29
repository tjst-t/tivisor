//! Whether this host can give a guest the CPUID that it had when it was saved (S-L2, S-V1).
//!
//! KVM accepts nearly every CPUID, so nobody else notices that a feature is missing. A saved CPUID
//! is therefore compared with the one that a new vCPU with the same place in the topology would
//! get here. Registers that nobody has named below must be the same, which includes everything
//! that follows from the topology. The guest may have had less than this host offers:
//!
//! - features that were not offered to it, for example by an older kernel
//! - lower limits, for example fewer bits of physical addresses
//!
//! Other CPUs of the same vendor cannot be compared like this, and are refused.

use std::collections::BTreeSet;
use std::fmt;

use kvm_bindings::{CpuId, KVM_CPUID_FLAG_SIGNIFCANT_INDEX, kvm_cpuid_entry2};

use super::physical_address_bits;

/// The CPUID of a saved vCPU has a value that this host cannot provide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuidMismatch {
    /// Leaf and subleaf.
    pub leaf: (u32, u32),
    /// Name of the register, `flags` if the host has other subleaves, or [`Self::ABOVE_HIGHEST`].
    pub register: &'static str,
    /// The value in the saved state.
    pub saved: u32,
    /// The value on this host.
    pub host: u32,
}

impl CpuidMismatch {
    /// The name of the register if the saved CPUID contradicts itself: it has this leaf, but its
    /// highest leaf is lower. The values are the highest leaves.
    pub const ABOVE_HIGHEST: &str = "highest leaf";
}

impl fmt::Display for CpuidMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            leaf: (leaf, subleaf),
            register,
            saved,
            host,
        } = self;
        if *register == Self::ABOVE_HIGHEST {
            return write!(
                f,
                "the saved CPUID contradicts itself: it has leaf {leaf:#x}, but its highest leaf \
                 is {saved:#x}"
            );
        }
        write!(
            f,
            "this host cannot provide the saved CPUID: {register} of leaf {leaf:#x}.{subleaf:#x} \
             was {saved:#010x}, and here it is {host:#010x}"
        )
    }
}

/// How a register may differ. Bits that belong to no field must be the same.
#[derive(Clone, Copy, Default)]
struct Rule {
    /// Features. The guest may have had fewer.
    features: u32,
    /// Numbers of several bits. The guest may have had a smaller one.
    limits: &'static [u32],
    /// What is compared elsewhere. Most of it is what KVM calculates from the registers of the
    /// vCPU, which is the same for all vCPUs that have not run. [`check_kept`] finds out whether it
    /// was right.
    state: u32,
}

const SAME: Rule = Rule {
    features: 0,
    limits: &[],
    state: 0,
};

const fn features(features: u32) -> Rule {
    Rule { features, ..SAME }
}

const FEATURES: Rule = features(u32::MAX);
const LIMIT: Rule = Rule {
    limits: &[u32::MAX],
    ..SAME
};
const STATE: Rule = Rule {
    state: u32::MAX,
    ..SAME
};

/// OSXSAVE.
const LEAF1_ECX_STATE: u32 = 1 << 27;
/// OSPKE.
const LEAF7_ECX_STATE: u32 = 1 << 4;
/// These bits tell what the CPU lacks: x87 does not save all pointers. A guest without them would
/// rely on that.
const LEAF7_EBX_LACKS: u32 = 1 << 6 | 1 << 13;
/// The same for AMD: data breakpoints that are not nested, writes to the base of FS and GS that do
/// not wait for other instructions, and a missing MSR (`SMM_CTL`).
const LEAF80000021_EAX_LACKS: u32 = 1 << 0 | 1 << 1 | 1 << 9;
/// This bit is a unit: the sizes of the L2 TLBs in leaf 0x80000006 are multiples of 32. The guest
/// would calculate wrong sizes with the other value.
const LEAF80000021_EAX_UNIT: u32 = 1 << 14;

/// Whether the leaf belongs to one feature: performance counters, XSAVE components, frequencies,
/// AVX10. The guest may also have had nothing there. Only all registers together tell that,
/// because 0 has a meaning in some of them.
fn is_optional(function: u32, index: u32) -> bool {
    match function {
        0xa | 0x15 | 0x16 | 0x24 | 0x8000_0022 => true,
        0xd => index > 1,
        _ => false,
    }
}

/// The rules for EAX, EBX, ECX and EDX.
fn rules(function: u32, index: u32) -> [Rule; 4] {
    match (function, index) {
        // The highest leaf, and a name.
        (0x0 | 0x4000_0000 | 0x8000_0000, _) => [LIMIT, SAME, SAME, SAME],
        (0x1, _) => {
            let ecx = Rule {
                state: LEAF1_ECX_STATE,
                ..features(!LEAF1_ECX_STATE)
            };
            [SAME, SAME, ecx, features(!super::LEAF1_EDX_HTT)]
        }
        (0x6 | 0x4000_0001 | 0x8000_0007, _) => [FEATURES; 4],
        (0x8000_0021, _) => {
            let eax = features(!(LEAF80000021_EAX_LACKS | LEAF80000021_EAX_UNIT));
            [eax, FEATURES, FEATURES, FEATURES]
        }
        (0x7, 0) => {
            let ecx = Rule {
                state: LEAF7_ECX_STATE,
                ..features(!LEAF7_ECX_STATE)
            };
            [LIMIT, features(!LEAF7_EBX_LACKS), ecx, FEATURES]
        }
        (0x7, _) => [FEATURES; 4],
        // The second register is the size for the current XCR0, and the third one that for all
        // components.
        (0xd, 0) => [FEATURES, STATE, LIMIT, FEATURES],
        (0xd, 1) => [FEATURES, STATE, FEATURES, FEATURES],
        (0x8000_0001, _) => {
            let ecx = features(!super::LEAF80000001_ECX_CMP_LEGACY);
            [SAME, SAME, ecx, FEATURES]
        }
        // Widths of physical and virtual addresses, and of those that KVM can map. 0 as the last
        // one means that there is no such limit, so `check_offered` compares what follows from it.
        (0x8000_0008, _) => {
            let widths = Rule {
                limits: &[0xff, 0xff << 8],
                state: 0xff << 16,
                ..SAME
            };
            [widths, FEATURES, SAME, SAME]
        }
        _ => [SAME; 4],
    }
}

/// Where a later version may show more bits than an earlier one, for EAX, EBX, ECX and EDX, and
/// whether it may show the leaf at all if the earlier one did not. Its guests can still be restored
/// then.
#[cfg(test)]
pub(crate) fn may_grow(function: u32, index: u32) -> ([u32; 4], bool) {
    let bits = rules(function, index).map(|rule| {
        let limits = rule.limits.iter().fold(0, |all, field| all | field);
        rule.features | limits
    });
    (bits, is_optional(function, index))
}

impl Rule {
    fn accepts(&self, saved: u32, host: u32) -> bool {
        let Self {
            features,
            limits,
            state,
        } = *self;
        let limited = limits.iter().fold(0, |all, field| all | field);
        let fixed = !(features | limited | state);
        saved & fixed == host & fixed
            && saved & features & !host == 0
            && limits.iter().all(|field| saved & field <= host & field)
    }
}

/// Compares the CPUID that a vCPU was given with the one that it has now, before it has run. KVM
/// changes what follows from its registers.
pub(crate) fn check_kept(given: &CpuId, now: &CpuId) -> Result<(), CpuidMismatch> {
    compare(given, now, |_, _| [SAME; 4], |_, _| false)
}

/// Compares all registers with their rules. A leaf that does not exist counts as 0.
fn compare(
    saved: &CpuId,
    host: &CpuId,
    rules: impl Fn(u32, u32) -> [Rule; 4],
    is_optional: impl Fn(u32, u32) -> bool,
) -> Result<(), CpuidMismatch> {
    let leaves = |cpuid: &CpuId| -> BTreeSet<_> {
        let entries = cpuid.as_slice().iter();
        entries.map(|e| (e.function, e.index)).collect()
    };
    for leaf in leaves(saved).union(&leaves(host)).copied() {
        let registers = |cpuid| {
            let entry = find(cpuid, leaf);
            entry.map_or([0; 4], |e| [e.eax, e.ebx, e.ecx, e.edx])
        };
        let (saved, host) = (registers(saved), registers(host));
        if saved == [0; 4] && is_optional(leaf.0, leaf.1) {
            continue;
        }
        let rules = rules(leaf.0, leaf.1);
        for (register, name) in ["EAX", "EBX", "ECX", "EDX"].into_iter().enumerate() {
            let (saved, host) = (saved[register], host[register]);
            if !rules[register].accepts(saved, host) {
                return Err(CpuidMismatch {
                    leaf,
                    register: name,
                    saved,
                    host,
                });
            }
        }
    }
    Ok(())
}

fn find(cpuid: &CpuId, (function, index): (u32, u32)) -> Option<&kvm_cpuid_entry2> {
    let mut entries = cpuid.as_slice().iter();
    entries.find(|e| (e.function, e.index) == (function, index))
}

/// Checks that the `saved` CPUID of a vCPU is consistent, and that this host can provide it. `host`
/// is that of a new vCPU.
pub(crate) fn check_saved(saved: &CpuId, host: &CpuId) -> Result<(), CpuidMismatch> {
    check_highest_leaves(saved, host)?;
    check_offered(saved, host)
}

/// Fails if there is a leaf above the highest one. KVM ignores some of these, for example the
/// widths of addresses, and TiVisor would not. No CPUID of KVM is like this.
fn check_highest_leaves(saved: &CpuId, host: &CpuId) -> Result<(), CpuidMismatch> {
    const EXTENDED: u32 = 0x8000_0000;
    let highest = |cpuid, first| find(cpuid, (first, 0)).map_or(0, |e| e.eax);
    for entry in saved.as_slice() {
        let first = match entry.function {
            0..0x4000_0000 => 0,
            EXTENDED.. => EXTENDED,
            // Those of the hypervisor.
            _ => continue,
        };
        let saved = highest(saved, first);
        if entry.function > saved.max(first) {
            return Err(CpuidMismatch {
                leaf: (entry.function, entry.index),
                register: CpuidMismatch::ABOVE_HIGHEST,
                saved,
                host: highest(host, first),
            });
        }
    }
    Ok(())
}

/// Compares the `saved` CPUID of a vCPU with that of a new one, which is `host`.
fn check_offered(saved: &CpuId, host: &CpuId) -> Result<(), CpuidMismatch> {
    for entry in saved.as_slice() {
        let same_leaf = |e: &&kvm_cpuid_entry2| e.function == entry.function;
        let on_host = host.as_slice().iter().find(same_leaf);
        // Without a leaf on the host, only the values count, which must then be 0.
        let flags = on_host.map_or(entry.flags & KVM_CPUID_FLAG_SIGNIFCANT_INDEX, |e| e.flags);
        // KVM would use the first of several entries that differ only in a number without a meaning.
        let has_meaning = flags & KVM_CPUID_FLAG_SIGNIFCANT_INDEX != 0;
        if entry.flags != flags || (!has_meaning && entry.index != 0) {
            return Err(CpuidMismatch {
                leaf: (entry.function, entry.index),
                register: "flags",
                saved: entry.flags,
                host: flags,
            });
        }
    }
    compare(saved, host, rules, is_optional)?;
    if physical_address_bits(saved) > physical_address_bits(host) {
        let leaf = (0x8000_0008, 0);
        let widths = |cpuid| find(cpuid, leaf).map_or(0, |e| e.eax);
        return Err(CpuidMismatch {
            leaf,
            register: "EAX",
            saved: widths(saved),
            host: widths(host),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    type Registers = [u32; 4];

    fn entry(function: u32, index: u32, registers: Registers) -> kvm_cpuid_entry2 {
        let [eax, ebx, ecx, edx] = registers;
        let has_index = matches!(function, 0x4 | 0x7 | 0xb | 0xd | 0x24);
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
    }

    fn list(entries: &[kvm_cpuid_entry2]) -> CpuId {
        CpuId::from_entries(entries).unwrap()
    }

    #[test]
    fn a_guest_may_have_had_less_but_nothing_else() {
        const OSXSAVE: u32 = 1 << 27;
        const HTT: u32 = 1 << 28;
        // Leaf, subleaf, register, the values of the guest and the host, and whether they fit.
        let cases: &[(u32, u32, usize, u32, u32, bool)] = &[
            // Highest leaves and names.
            (0x0, 0, 0, 0x16, 0x20, true),
            (0x0, 0, 0, 0x20, 0x16, false),
            (0x0, 0, 1, 1, 3, false),
            (0x4000_0000, 0, 2, 1, 3, false),
            (0x8000_0000, 0, 0, 0x8000_0021, 0x8000_0008, false),
            // The model, and the APIC ID.
            (0x1, 0, 0, 0x806f0, 0x806f8, false),
            (0x1, 0, 1, 0, 1 << 24, false),
            // Features, but KVM calculates one bit.
            (0x1, 0, 2, 0b01, 0b11, true),
            (0x1, 0, 2, 0b11, 0b01, false),
            (0x1, 0, 2, OSXSAVE, 0, true),
            // This one depends on the topology.
            (0x1, 0, 3, 0, HTT, false),
            (0x1, 0, 3, 1, HTT | 1, false),
            (0x1, 0, 3, HTT, HTT | 1, true),
            (0x1, 0, 3, 2, 1, false),
            // Caches and topology.
            (0x4, 1, 0, 0, 1, false),
            (0xb, 1, 1, 2, 4, false),
            (0x6, 0, 0, 0, 4, true),
            (0x6, 0, 0, 4, 0, false),
            (0x7, 0, 0, 1, 2, true),
            (0x7, 0, 0, 2, 1, false),
            (0x7, 0, 1, 1 << 5, 1 << 5 | 1 << 3, true),
            (0x7, 0, 1, 1 << 3, 1 << 5, false),
            (0x7, 0, 1, 0, 1 << 13, false),
            (0x7, 0, 1, 1 << 6, 0, false),
            (0x7, 0, 2, LEAF7_ECX_STATE, 0, true),
            (0x7, 0, 2, 1, 0, false),
            (0x7, 0, 3, 1, 3, true),
            (0x7, 0, 3, 2, 1, false),
            (0x7, 2, 3, 1, 0, false),
            // All or nothing.
            (0xa, 0, 0, 0, 0x0730_0805, true),
            (0xa, 0, 0, 0x0730_0405, 0x0730_0805, false),
            (0x15, 0, 2, 0, 25_000_000, true),
            (0x15, 0, 2, 24_000_000, 25_000_000, false),
            (0x24, 0, 1, 1, 2, false),
            // XSAVE.
            (0xd, 0, 0, 7, 0xe7, true),
            (0xd, 0, 0, 0xe7, 7, false),
            (0xd, 0, 1, 2696, 576, true),
            (0xd, 0, 2, 832, 2696, true),
            (0xd, 0, 2, 2696, 832, false),
            (0xd, 1, 0, 1, 0xf, true),
            (0xd, 1, 0, 0x1f, 0xf, false),
            (0xd, 5, 0, 0, 64, true),
            (0xd, 5, 1, 1088, 1024, false),
            // Hypervisor and other vendors.
            (0x4000_0001, 0, 0, 1, 3, true),
            (0x4000_0001, 0, 0, 1 << 24, 0, false),
            (0x8000_0001, 0, 2, 0, 1 << 1, false),
            (0x8000_0001, 0, 2, 1, 1 | 1 << 5, true),
            (0x8000_0001, 0, 3, 1 << 29, 0, false),
            (0x8000_0007, 0, 3, 1 << 8, 0, false),
            (0x8000_0021, 0, 0, 0, 1 << 2, true),
            (0x8000_0021, 0, 0, 1 << 2, 0, false),
            (0x8000_0021, 0, 0, 0, 1, false),
            (0x8000_0021, 0, 0, 0, 1 << 1, false),
            (0x8000_0021, 0, 0, 0, 1 << 9, false),
            (0x8000_0021, 0, 0, 1 << 9, 0, false),
            (0x8000_0021, 0, 0, 0, 1 << 14, false),
            (0x8000_0021, 0, 0, 1 << 14, 0, false),
            (0x8000_0021, 0, 2, 0, 1 << 1, true),
            (0x8000_0022, 0, 1, 0, 6, true),
            (0x8000_0022, 0, 1, 4, 6, false),
            // Addresses: each width counts for itself.
            (0x8000_0008, 0, 0, 0x302e, 0x3934, true),
            (0x8000_0008, 0, 0, 0x3934, 0x302e, false),
            (0x8000_0008, 0, 0, 0x392e, 0x3034, false),
            (0x8000_0008, 0, 1, 1, 0, false),
            // Nobody knows these.
            (0x1234, 0, 0, 0, 1, false),
            (0x8000_0002, 0, 3, 1, 3, false),
        ];
        for &(leaf, subleaf, register, guest, host, fits) in cases {
            let cpuid = |value| {
                let mut registers = [0; 4];
                registers[register] = value;
                list(&[entry(leaf, subleaf, registers)])
            };
            let (guest, host) = (cpuid(guest), cpuid(host));
            let result = check_offered(&guest, &host);
            let name = format!("{leaf:#x}.{subleaf:#x}, register {register}");
            assert_eq!(result.is_ok(), fits, "{name}: {result:?}");
            if let Err(e) = result {
                assert_eq!(e.leaf, (leaf, subleaf), "{name}");
                assert_eq!(e.register, ["EAX", "EBX", "ECX", "EDX"][register]);
            }
            // The same is always right, and after the values were set, nothing else.
            for cpuid in [&guest, &host] {
                assert_eq!(check_offered(cpuid, cpuid), Ok(()), "{name}");
                assert_eq!(check_kept(cpuid, cpuid), Ok(()), "{name}");
            }
            assert!(check_kept(&guest, &host).is_err(), "{name}");
        }
    }

    /// The tests that compare with releases use [`rules`], so they do not notice that a rule accepts more
    /// than before. The guest would then have something that its new host does not have.
    #[test]
    fn no_rule_accepts_more_than_intended() {
        const ALL: u32 = u32::MAX;
        const NUMBER: u32 = ALL >> 1;
        // Leaf, subleaf, register, bits that the guest may have lacked, bits that do not count, and
        // bits that the guest may have had if the host has the next higher one instead. The last ones
        // are those of numbers and those that do not count, but no features.
        let expected = [
            (0x0, 0, 0, ALL, 0, NUMBER),
            (0x1, 0, 2, ALL, 1 << 27, 1 << 27),
            (0x1, 0, 3, !(1 << 28), 0, 0),
            (0x7, 0, 0, ALL, 0, NUMBER),
            (0x7, 0, 1, !(1 << 6 | 1 << 13), 0, 0),
            (0x7, 0, 2, ALL, 1 << 4, 1 << 4),
            (0x7, 0, 3, ALL, 0, 0),
            (0xd, 0, 0, ALL, 0, 0),
            (0xd, 0, 1, ALL, ALL, ALL),
            (0xd, 0, 2, ALL, 0, NUMBER),
            (0xd, 0, 3, ALL, 0, 0),
            (0xd, 1, 0, ALL, 0, 0),
            (0xd, 1, 1, ALL, ALL, ALL),
            (0xd, 1, 2, ALL, 0, 0),
            (0xd, 1, 3, ALL, 0, 0),
            (0x4000_0000, 0, 0, ALL, 0, NUMBER),
            (0x8000_0000, 0, 0, ALL, 0, NUMBER),
            (0x8000_0001, 0, 2, !(1 << 1), 0, 0),
            (0x8000_0001, 0, 3, ALL, 0, 0),
            (0x8000_0008, 0, 0, 0x00ff_ffff, 0x00ff_0000, 0x007f_7f7f),
            (0x8000_0008, 0, 1, ALL, 0, 0),
            (
                0x8000_0021,
                0,
                0,
                !(1 << 0 | 1 << 1 | 1 << 9 | 1 << 14),
                0,
                0,
            ),
            (0x8000_0021, 0, 1, ALL, 0, 0),
            (0x8000_0021, 0, 2, ALL, 0, 0),
            (0x8000_0021, 0, 3, ALL, 0, 0),
        ];
        let only_features = [
            (0x6, 0),
            (0x7, 1),
            (0x7, 2),
            (0x4000_0001, 0),
            (0x8000_0007, 0),
        ];
        let optional = [(0xa, 0), (0x15, 0), (0x16, 0), (0x24, 0), (0x8000_0022, 0)];
        let leaves = crate::cpuid::shown(false).into_iter();
        let leaves = leaves.flat_map(|(leaf, index, _)| {
            let indexes = index.map_or(0..4, |index| index..index + 1);
            indexes.map(move |index| (leaf, index))
        });
        // The leaves that are calculated, and one that nobody knows.
        let others = [0xb, 0x1f, 0x8000_0026, 0x1234].map(|leaf| (leaf, 0));
        let components = (2..32).map(|index| (0xd, index));
        for (leaf, index) in leaves.chain(others).chain(components) {
            if index > 0 && !matches!(leaf, 0x4 | 0x7 | 0xb | 0xd | 0x24 | 0x8000_001d) {
                continue;
            }
            let is_component = leaf == 0xd && index >= 2;
            assert_eq!(
                is_optional(leaf, index),
                is_component || optional.contains(&(leaf, index)),
                "{leaf:#x}.{index}"
            );
            for register in 0..4 {
                let mut lines = expected.iter();
                let line = lines.find(|(l, i, r, ..)| (*l, *i, *r) == (leaf, index, register));
                let all = if only_features.contains(&(leaf, index)) {
                    ALL
                } else {
                    0
                };
                let expected =
                    line.map_or((all, 0, 0), |(.., fewer, any, less)| (*fewer, *any, *less));
                let rule = rules(leaf, index)[register];
                let bits = |accepts: &dyn Fn(u32) -> bool| {
                    let bits = (0..32).map(|bit| 1 << bit).filter(|bit| accepts(*bit));
                    bits.fold(0, |all, bit| all | bit)
                };
                let found = (
                    bits(&|bit| rule.accepts(0, bit)),
                    bits(&|bit| rule.accepts(bit, 0)),
                    bits(&|bit| rule.accepts(bit, bit << 1)),
                );
                assert_eq!(found, expected, "{leaf:#x}.{index}, register {register}");
            }
        }
    }

    /// A single 0 can have a meaning: in EBX of leaf 0xA, it is that all events exist.
    #[test]
    fn a_feature_with_its_own_leaf_is_missing_only_as_a_whole() {
        for (leaf, subleaf) in [
            (0xa, 0),
            (0xd, 2),
            (0xd, 9),
            (0x15, 0),
            (0x16, 0),
            (0x24, 0),
            (0x8000_0022, 0),
        ] {
            let host = [1, 2, 3, 4];
            let check = |guest| {
                let list = |registers| list(&[entry(leaf, subleaf, registers)]);
                check_offered(&list(guest), &list(host)).is_ok()
            };
            assert!(check([0; 4]));
            assert!(check(host));
            for register in 0..4 {
                let mut guest = host;
                guest[register] = 0;
                assert!(!check(guest), "{leaf:#x}.{subleaf}: {register}");
            }
        }
    }

    /// KVM would ignore the widths of the addresses, for example, and the guest would have fewer.
    #[test]
    fn no_leaf_can_be_above_the_highest_one() {
        let highest = |first, last| entry(first, 0, [last, 0, 0, 0]);
        let check = |entries: &[kvm_cpuid_entry2]| {
            let cpuid = list(entries);
            check_saved(&cpuid, &cpuid).map_err(|e| (e.leaf, e.register, e.saved))
        };
        let widths = entry(0x8000_0008, 0, [0x302e, 0, 0, 0]);
        let basic = [highest(0, 7), entry(0x7, 1, [1, 0, 0, 0])];
        assert_eq!(check(&basic), Ok(()));
        assert_eq!(check(&[highest(0x8000_0000, 0x8000_0008), widths]), Ok(()));
        // The ranges are separate, and those of the hypervisor are not checked.
        let hypervisor = entry(0x4000_0001, 0, [1, 0, 0, 0]);
        assert_eq!(check(&[highest(0, 0), hypervisor]), Ok(()));

        let above = |leaf, last| Err((leaf, CpuidMismatch::ABOVE_HIGHEST, last));
        let low = [highest(0x8000_0000, 0x8000_0007), widths];
        assert_eq!(check(&low), above((0x8000_0008, 0), 0x8000_0007));
        // Then KVM does not know the highest leaf either.
        assert_eq!(check(&[widths]), above((0x8000_0008, 0), 0));
        assert_eq!(
            check(&[highest(0, 6), basic[1], highest(0x8000_0000, 0x8000_0008)]),
            above((0x7, 1), 6)
        );
        let error = check_saved(&list(&low), &list(&low)).unwrap_err();
        let text = "leaf 0x80000008, but its highest leaf is 0x80000007";
        assert!(error.to_string().contains(text), "{error}");
    }

    #[test]
    fn a_leaf_that_does_not_exist_counts_as_zero() {
        let none = list(&[]);
        let features = |bits| list(&[entry(0x7, 1, [bits, 0, 0, 0])]);
        assert_eq!(check_offered(&none, &features(1)), Ok(()));
        assert_eq!(check_offered(&features(0), &none), Ok(()));
        assert!(check_offered(&features(1), &none).is_err());
        let topology = list(&[entry(0xb, 1, [4, 8, 0x201, 0])]);
        assert!(check_offered(&none, &topology).is_err());
        assert!(check_offered(&topology, &none).is_err());
    }

    /// KVM looks at the number of a subleaf only if a flag says so.
    #[test]
    fn entries_that_kvm_would_find_in_another_way_are_refused() {
        let right = entry(0x1, 0, [1, 2, 3, 4]);
        let host = list(&[right]);
        let flags = |entries: &[kvm_cpuid_entry2]| {
            let error = check_offered(&list(entries), &host).unwrap_err();
            assert_eq!(error.register, "flags");
        };
        let other_index = kvm_cpuid_entry2 { index: 1, ..right };
        flags(&[right, other_index]);
        flags(&[other_index, right]);
        let other_flags = kvm_cpuid_entry2 {
            flags: KVM_CPUID_FLAG_SIGNIFCANT_INDEX,
            ..right
        };
        flags(&[other_flags]);
        // Also without such a leaf on the host.
        flags(&[right, entry(0x9999, 1, [0; 4])]);
    }

    /// The first width counts if the last one is 0 (S-V1).
    #[test]
    fn a_guest_without_a_lower_limit_for_addresses_can_have_more() {
        let guest = |eax| list(&[entry(0x8000_0008, 0, [eax, 0, 0, 0])]);
        // Both have 48 bits, which only one of them says.
        for (saved, host) in [(48 << 16 | 0x3930, 0x3930), (0x3930, 48 << 16 | 0x3930)] {
            assert_eq!(check_offered(&guest(saved), &guest(host)), Ok(()));
        }
        let host = guest(48 << 16 | 0x3934);
        assert_eq!(check_offered(&guest(48 << 16 | 0x3934), &host), Ok(()));
        assert_eq!(check_offered(&guest(46 << 16 | 0x3934), &host), Ok(()));
        assert_eq!(check_offered(&guest(0x302e), &host), Ok(()));
        let error = check_offered(&guest(0x3934), &host).unwrap_err();
        assert_eq!((error.saved, error.host), (0x3934, 0x0030_3934));
        assert!(error.to_string().contains("EAX of leaf 0x80000008.0x0"));
    }
}
