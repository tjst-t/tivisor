//! The MSRs of a vCPU that are saved (S-L1).
//!
//! The list has everything in the table below that the guest can use, and everything else
//! that KVM lists (`KVM_GET_MSR_INDEX_LIST`), so that a newer KVM cannot make it
//! incomplete. [`EXCLUDED`] tells what is left out, and why.
//!
//! | MSRs | Saved if |
//! |---|---|
//! | Feature MSRs: `FEATURE_CONTROL`, `BIOS_SIGN_ID`, `PLATFORM_INFO`, `ARCH_CAPABILITIES`, `PERF_CAPABILITIES`, those of VMX, `DE_CFG` | KVM lists them, and the CPUID offers the feature |
//! | `XFD`, `XFD_ERR`, `XSS` | the CPUID offers them. KVM lists them only on some hosts |
//! | `UMWAIT_CONTROL` | the CPUID offers WAITPKG |
//! | MTRRs: default type, variable and fixed ranges | the CPUID offers them. KVM never lists them |
//! | Machine checks: the 32 banks that a vCPU of KVM has without `KVM_X86_SETUP_MCE` | the CPUID offers them. KVM never lists them |
//! | Machine checks: `MCi_CTL2` of the banks. Always 0, because TiVisor does not offer interrupts for corrected errors (CMCI) | as the banks |
//! | Machine checks: `MCG_STATUS`, `MCG_CTL`, `MCG_EXT_CTL` | KVM lists them |
//! | `SYSENTER_*`, `STAR`, `LSTAR`, `CSTAR`, `SYSCALL_MASK`, `KERNEL_GS_BASE`, `TSC_AUX`, `PAT` | KVM lists them |
//! | `TSC_ADJUST`. Writing it from here does not move the TSC | KVM lists it |
//! | `SPEC_CTRL`, `TSX_CTRL`, `MISC_ENABLE`, `MISC_FEATURES_ENABLES`, `POWER_CTL`, `HWCR`, `BNDCFGS` | KVM lists them |
//! | `SMBASE`, `SMI_COUNT`. The VMs have no SMM, but this makes the state complete without an exception | KVM lists them |
//! | Debugging and performance counters | KVM lists them |
//! | MSRs of KVM: clock, wall clock, steal time, asynchronous page faults, PV EOI, polling | KVM lists them |
//! | MSRs of Hyper-V, without the clocks | KVM lists them, and the CPUID offers Hyper-V |
//!
//! `APIC_BASE`, `EFER`, `FS_BASE` and `GS_BASE` are in the special registers. The CPUID
//! hides features with MSRs that KVM does not return, such as the branch records (LBR).
//! `tests/linux_msrs.rs` checks that Linux writes nothing else.

use std::collections::BTreeMap;
use std::ops::RangeInclusive;

use kvm_bindings::{CpuId, Msrs, kvm_msr_entry};
use kvm_ioctls::VcpuFd;

use super::StateError;

const TSC: u32 = 0x10;
const FEATURE_CONTROL: u32 = 0x3a;
const BIOS_SIGN_ID: u32 = 0x8b;
const PLATFORM_INFO: u32 = 0xce;
const UMWAIT_CONTROL: u32 = 0xe1;
const ARCH_CAPABILITIES: u32 = 0x10a;
const XFD: u32 = 0x1c4;
const XFD_ERR: u32 = 0x1c5;
const PERF_CAPABILITIES: u32 = 0x345;
const TSC_DEADLINE: u32 = 0x6e0;
const XSS: u32 = 0xda0;
const DE_CFG: u32 = 0xc001_1029;
const VMX: RangeInclusive<u32> = 0x480..=0x493;
const HYPERV: RangeInclusive<u32> = 0x4000_0000..=0x4000_01ff;

/// Four for each of the 32 banks that KVM gives a vCPU.
const MACHINE_CHECK_BANKS: RangeInclusive<u32> = 0x400..=0x47f;
/// `MCi_CTL2`, one for each bank.
const MACHINE_CHECK_CONTROLS: RangeInclusive<u32> = 0x280..=0x29f;
const MTRRS: [RangeInclusive<u32>; 5] = [
    0x200..=0x20f, // 8 variable ranges
    0x250..=0x250,
    0x258..=0x259,
    0x268..=0x26f,
    0x2ff..=0x2ff,
];

/// MSRs that KVM lists and that are not saved here.
const EXCLUDED: &[RangeInclusive<u32>] = &[
    // Belongs to the clocks of the VM.
    TSC..=TSC,
    // Written last, so it is an item of its own.
    TSC_DEADLINE..=TSC_DEADLINE,
    // Other numbers for the wall clock and the clock of KVM.
    0x11..=0x12,
    // Clocks of Hyper-V: the run time of the vCPU and the reference time.
    0x4000_0010..=0x4000_0010,
    0x4000_0020..=0x4000_0020,
    // The frequencies of the TSC and the LAPIC, which the guest cannot change.
    0x4000_0022..=0x4000_0023,
];

/// KVM handles at most this many MSRs in one call.
const AT_ONCE: usize = 255;

/// One MSR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Msr {
    /// Its number.
    pub index: u32,
    /// Its value.
    pub value: u64,
}

/// Which MSRs of a vCPU are saved, in the order in which they are written.
#[derive(Debug)]
pub(crate) struct MsrList(Vec<Item>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Item {
    index: u32,
    /// Whether every saved state has it. A state from an older kernel can lack what only a
    /// newer KVM lists. The guest cannot have used it there.
    required: bool,
}

enum Register {
    Eax,
    Ecx,
    Edx,
}

/// The register of a CPUID leaf, or 0 if the guest does not have the leaf.
fn cpuid_register(cpuid: &CpuId, function: u32, index: u32, register: Register) -> u32 {
    let mut leaves = cpuid.as_slice().iter();
    let leaf = leaves.find(|l| l.function == function && l.index == index);
    leaf.map_or(0, |l| match register {
        Register::Eax => l.eax,
        Register::Ecx => l.ecx,
        Register::Edx => l.edx,
    })
}

impl MsrList {
    /// `listed` is what KVM lists, `features` its list of feature MSRs. `cpuid` belongs to
    /// the guest.
    pub(crate) fn new(listed: &[u32], features: &[u32], cpuid: &CpuId) -> Self {
        let bit = |function, index, register, bit: u32| {
            cpuid_register(cpuid, function, index, register) >> bit & 1 == 1
        };
        // The guest cannot use these MSRs without the feature.
        let is_usable = |index: u32| match index {
            ARCH_CAPABILITIES => bit(7, 0, Register::Edx, 29),
            PERF_CAPABILITIES => bit(1, 0, Register::Ecx, 15),
            XSS => bit(0xd, 1, Register::Eax, 3),
            XFD | XFD_ERR => bit(0xd, 1, Register::Eax, 4),
            i if VMX.contains(&i) => bit(1, 0, Register::Ecx, 5),
            i if HYPERV.contains(&i) => {
                let interface = cpuid_register(cpuid, 0x4000_0001, 0, Register::Eax);
                interface == u32::from_le_bytes(*b"Hv#1")
            }
            _ => true,
        };
        let mut items: BTreeMap<u32, bool> = listed.iter().map(|&i| (i, false)).collect();
        // The only feature MSR that a guest can write and KVM does not list.
        if features.contains(&DE_CFG) {
            items.insert(DE_CFG, false);
        }
        items.extend([(XSS, true), (XFD, true), (XFD_ERR, true)]);
        // The guest sees the feature, so its MSR must be there.
        if bit(7, 0, Register::Ecx, 5) {
            items.insert(UMWAIT_CONTROL, true);
        }
        if bit(1, 0, Register::Edx, 12) {
            items.extend(MTRRS.into_iter().flatten().map(|i| (i, true)));
        }
        if bit(1, 0, Register::Edx, 7) && bit(1, 0, Register::Edx, 14) {
            items.extend(MACHINE_CHECK_BANKS.map(|i| (i, true)));
            items.extend(MACHINE_CHECK_CONTROLS.map(|i| (i, true)));
        }
        items.retain(|i, _| is_usable(*i) && !is_excluded(*i));
        let mut items: Vec<_> = items
            .into_iter()
            .map(|(index, required)| Item { index, required })
            .collect();
        items.sort_by_key(|item| step(item.index));
        Self(items)
    }

    /// Reads all of them.
    pub(super) fn read(&self, fd: &VcpuFd) -> Result<Vec<Msr>, StateError> {
        let indices: Vec<_> = self.0.iter().map(|item| item.index).collect();
        read(fd, &indices)
    }

    /// Checks that `msrs` are the MSRs of this list, and puts them into its order.
    pub(super) fn sort(&self, msrs: &[Msr]) -> Result<Vec<Msr>, StateError> {
        let mut values = BTreeMap::new();
        for msr in msrs {
            if !self.0.iter().any(|item| item.index == msr.index) {
                return Err(StateError::UnknownMsr(msr.index));
            }
            if values.insert(msr.index, msr.value).is_some() {
                return Err(StateError::RepeatedMsr(msr.index));
            }
        }
        let mut sorted = Vec::with_capacity(values.len());
        for &Item { index, required } in &self.0 {
            match values.get(&index) {
                Some(&value) => sorted.push(Msr { index, value }),
                None if required => return Err(StateError::MissingMsr(index)),
                None => {}
            }
        }
        Ok(sorted)
    }
}

fn is_excluded(index: u32) -> bool {
    EXCLUDED.iter().any(|range| range.contains(&index))
}

/// 0 for feature MSRs, which are written first. 1 for the others.
fn step(index: u32) -> u32 {
    match index {
        // Other MSRs accept only what these allow, and the last one resets the counters.
        FEATURE_CONTROL | BIOS_SIGN_ID | PLATFORM_INFO | ARCH_CAPABILITIES | PERF_CAPABILITIES
        | DE_CFG => 0,
        i if VMX.contains(&i) => 0,
        _ => 1,
    }
}

pub(super) fn read(fd: &VcpuFd, indices: &[u32]) -> Result<Vec<Msr>, StateError> {
    let mut result = Vec::with_capacity(indices.len());
    for part in indices.chunks(AT_ONCE) {
        let mut msrs = entries(part.iter().map(|&index| (index, 0)));
        let count = fd
            .get_msrs(&mut msrs)
            .map_err(super::failed("read the MSRs"))?;
        // KVM stops at the first one that it refuses.
        if let Some(&index) = part.get(count) {
            return Err(StateError::ReadMsr(index));
        }
        result.extend(msrs.as_slice().iter().map(|entry| Msr {
            index: entry.index,
            value: entry.data,
        }));
    }
    Ok(result)
}

pub(super) fn write(fd: &VcpuFd, msrs: &[Msr]) -> Result<(), StateError> {
    for part in msrs.chunks(AT_ONCE) {
        let count = fd
            .set_msrs(&entries(part.iter().map(|msr| (msr.index, msr.value))))
            .map_err(super::failed("write the MSRs"))?;
        if let Some(msr) = part.get(count) {
            return Err(StateError::WriteMsr(msr.index));
        }
    }
    Ok(())
}

/// At most [`AT_ONCE`] MSRs.
fn entries(msrs: impl Iterator<Item = (u32, u64)>) -> Msrs {
    let entries: Vec<_> = msrs
        .map(|(index, data)| kvm_msr_entry {
            index,
            data,
            ..Default::default()
        })
        .collect();
    Msrs::from_entries(&entries).expect("the number of MSRs is within the limit")
}

/// Those of `msrs`, which must be sorted, that tell what the CPU has.
pub(super) fn features(msrs: &[Msr]) -> &[Msr] {
    &msrs[..msrs.partition_point(|msr| step(msr.index) == 0)]
}

pub(super) fn read_tsc_deadline(fd: &VcpuFd) -> Result<u64, StateError> {
    Ok(read(fd, &[TSC_DEADLINE])?[0].value)
}

pub(super) fn write_tsc_deadline(fd: &VcpuFd, value: u64) -> Result<(), StateError> {
    write(
        fd,
        &[Msr {
            index: TSC_DEADLINE,
            value,
        }],
    )
}

#[cfg(test)]
mod tests {
    use kvm_bindings::kvm_cpuid_entry2;

    use super::*;

    const PAT: u32 = 0x277;

    #[test]
    fn more_msrs_than_fit_into_one_call_are_handled() {
        let vm = super::super::tests::vm();
        let vcpu = vm.create_vcpus().unwrap().remove(0);
        for count in [AT_ONCE, AT_ONCE + 1, 3 * AT_ONCE] {
            let msrs = read(vcpu.fd(), &vec![PAT; count]).unwrap();
            assert_eq!(msrs.len(), count);
            write(vcpu.fd(), &msrs).unwrap();
        }
        // The error has the number, also after the first call.
        for place in [0, 1, AT_ONCE - 1, AT_ONCE, 2 * AT_ONCE] {
            let mut indices = vec![PAT; 3 * AT_ONCE];
            indices[place] = 0x1234;
            let error = read(vcpu.fd(), &indices);
            assert_eq!(error, Err(StateError::ReadMsr(0x1234)), "{place}");
        }
    }

    #[test]
    fn whatever_kvm_lists_is_saved_or_left_out_for_a_reason() {
        let kvm = kvm_ioctls::Kvm::new().unwrap();
        let vm = super::super::tests::vm();
        let vcpu = vm.create_vcpus().unwrap().remove(0);
        let saved = |index: u32| vcpu.msrs().0.iter().any(|item| item.index == index);
        let mut refused = Vec::new();
        for &index in kvm.get_msr_index_list().unwrap().as_slice() {
            if saved(index) || is_excluded(index) || HYPERV.contains(&index) {
                continue;
            }
            // The CPUID hides these. KVM can still read some of them.
            let known = VMX.contains(&index) || index == PERF_CAPABILITIES;
            let unreadable = read(vcpu.fd(), &[index]).is_err();
            assert!(known || unreadable, "MSR {index:#x} is not saved");
            if unreadable {
                refused.push(index);
            }
        }
        println!("KVM lists these, but refuses to read them: {refused:x?}");
    }

    /// The numbers in the list for a guest with these registers of its CPUID.
    fn list(listed: &[u32], features: &[u32], cpuid: &[kvm_cpuid_entry2]) -> Vec<u32> {
        let cpuid = CpuId::from_entries(cpuid).unwrap();
        let list = MsrList::new(listed, features, &cpuid).0;
        list.iter().map(|item| item.index).collect()
    }

    #[test]
    fn the_list_follows_the_cpuid() {
        const SYSENTER_CS: u32 = 0x174;
        const REFERENCE_TIME: u32 = 0x4000_0020;
        const GUEST_OS_ID: u32 = 0x4000_0000;
        let leaf = |function, index| kvm_cpuid_entry2 {
            function,
            index,
            ..Default::default()
        };
        let listed = [
            TSC,
            0x11,
            0x12,
            SYSENTER_CS,
            ARCH_CAPABILITIES,
            PERF_CAPABILITIES,
            0x480,
            TSC_DEADLINE,
            GUEST_OS_ID,
            REFERENCE_TIME,
        ];
        assert_eq!(list(&listed, &[], &[]), [SYSENTER_CS]);

        let mut basic = leaf(1, 0);
        basic.ecx = 1 << 15 | 1 << 5;
        let mut extended = leaf(7, 0);
        extended.edx = 1 << 29;
        // The feature MSRs come first.
        let expected = [ARCH_CAPABILITIES, PERF_CAPABILITIES, 0x480, SYSENTER_CS];
        assert_eq!(list(&listed, &[], &[basic, extended]), expected);

        let mut hyperv = leaf(0x4000_0001, 0);
        hyperv.eax = u32::from_le_bytes(*b"Hv#1");
        assert_eq!(list(&listed, &[], &[hyperv]), [SYSENTER_CS, GUEST_OS_ID]);

        let mut waitpkg = leaf(7, 0);
        waitpkg.ecx = 1 << 5;
        assert_eq!(list(&[], &[], &[waitpkg]), [UMWAIT_CONTROL]);

        let mut xsave = leaf(0xd, 1);
        xsave.eax = 1 << 4;
        assert_eq!(list(&[], &[], &[xsave]), [XFD, XFD_ERR]);
        xsave.eax = 1 << 3;
        assert_eq!(list(&[], &[], &[xsave]), [XSS]);
        assert_eq!(list(&[], &[0x480, DE_CFG], &[]), [DE_CFG]);

        let mut basic = leaf(1, 0);
        basic.edx = 1 << 12;
        let mtrrs = list(&[], &[], &[basic]);
        assert_eq!(mtrrs.len(), 16 + 1 + 2 + 8 + 1);
        basic.edx = 1 << 7;
        assert_eq!(list(&[], &[], &[basic]), []);
        basic.edx = 1 << 7 | 1 << 14;
        assert_eq!(list(&[], &[], &[basic]).len(), 5 * 32);
    }

    #[test]
    fn only_msrs_that_another_kernel_may_lack_can_be_missing() {
        let list = MsrList(vec![
            Item {
                index: 1,
                required: true,
            },
            Item {
                index: 2,
                required: false,
            },
        ]);
        let msr = |index| Msr { index, value: 7 };
        assert_eq!(list.sort(&[msr(2), msr(1)]), Ok(vec![msr(1), msr(2)]));
        assert_eq!(list.sort(&[msr(1)]), Ok(vec![msr(1)]));
        assert_eq!(list.sort(&[msr(2)]), Err(StateError::MissingMsr(1)));
    }
}
