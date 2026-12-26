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
//! | `DEBUGCTL` | always. Linux 6.12 does not list it |
//! | Last branch records, DS area, performance counters | KVM lists them |
//! | MSRs of KVM: clock, steal time, asynchronous page faults, PV EOI, polling | KVM lists them |
//! | MSRs of Hyper-V, without the clocks | KVM lists them, and the CPUID offers Hyper-V |
//!
//! The bits of the CPUID also tell which MSRs a state must have ([`of_features`]). If KVM
//! refuses to read one of them, saving fails.
//!
//! `APIC_BASE`, `EFER`, `FS_BASE` and `GS_BASE` are in the special registers. The CPUID
//! hides features with MSRs that KVM does not return, such as the branch records (LBR).
//! `tests/linux_msrs.rs` checks that Linux writes nothing else.

use std::collections::BTreeMap;
use std::ops::RangeInclusive;

use kvm_bindings::{CpuId, Msrs, kvm_msr_entry, kvm_sregs2};
use kvm_ioctls::{Kvm, VcpuFd};

use super::{StateError, efer};
use crate::saved::format::record;

const TSC: u32 = 0x10;
const TSC_ADJUST: u32 = 0x3b;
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
const DEBUGCTL: u32 = 0x1d9;
const KVM_WALL_CLOCK: u32 = 0x4b56_4d00;
const TSX_CTRL: u32 = 0x122;
const PAT: u32 = 0x277;
const VIRT_SPEC_CTRL: u32 = 0xc001_011f;
const DE_CFG: u32 = 0xc001_1029;
const VMX: RangeInclusive<u32> = 0x480..=0x493;
/// Bits of `ARCH_CAPABILITIES` that tell about a weakness of the CPU: RSBA and RRSBA. A guest that
/// does not know about it is not protected. The other bits tell about features, or that the CPU
/// does not have a weakness.
const WEAKNESSES: u64 = 1 << 2 | 1 << 19;
/// Bit of `ARCH_CAPABILITIES` for guests that have VMs too: they do not have to flush the L1 cache.
/// It depends on settings of the host, and no guest of TiVisor has VMs yet.
const SKIP_L1DFL_VMENTRY: u64 = 1 << 3;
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
    // The wall clock of KVM, and the older number for it. Writing its address makes KVM write
    // the time to the RAM of the guest at once. The guest reads 0 afterwards, but it only
    // uses this MSR to ask for the time.
    KVM_WALL_CLOCK..=KVM_WALL_CLOCK,
    0x11..=0x11,
    // The older number for the clock of KVM.
    0x12..=0x12,
    // Clocks of Hyper-V: the run time of the vCPU and the reference time.
    0x4000_0010..=0x4000_0010,
    0x4000_0020..=0x4000_0020,
    // The frequencies of the TSC and the LAPIC, which the guest cannot change.
    0x4000_0022..=0x4000_0023,
];

/// MSRs that a restore can leave out if KVM does not list them here and their value is 0, with
/// the reason (S-L2). KVM lists some MSRs that a guest cannot use, and which ones depends
/// on its version. Whether KVM lists them or not, a guest sees the same.
///
/// This is only for CPUs of Intel. On those of AMD, guests can use some of them, and the initial
/// value is not defined.
const NOT_NEEDED: &[NotNeeded] = &[
    // The first performance counters of AMD, and the area where SVM saves the state of the host.
    // CPUs of Intel do not have them. The guest reads 0, and KVM ignores what it writes.
    NotNeeded {
        msrs: 0xc001_0000..=0xc001_0007,
        without: None,
    },
    NotNeeded {
        msrs: 0xc001_0117..=0xc001_0117,
        without: None,
    },
    // PEBS_ENABLE and DS_AREA belong to the debug store. Without it, the guest cannot access them.
    NotNeeded {
        msrs: 0x3f1..=0x3f1,
        without: Some((1, Register::Edx, 21)),
    },
    NotNeeded {
        msrs: 0x600..=0x600,
        without: Some((1, Register::Edx, 21)),
    },
    // The last branch and the last exception. A CPU that is switched on has 0 there, and a guest
    // cannot write them.
    NotNeeded {
        msrs: 0x1db..=0x1de,
        without: None,
    },
];

/// MSRs that a guest cannot use, so that the value 0 has no meaning.
#[derive(Debug)]
struct NotNeeded {
    msrs: RangeInclusive<u32>,
    /// The guest must not have this feature: leaf, register and bit of the CPUID.
    without: Option<(u32, Register, u32)>,
}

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

record!(Msr {
    index: u32,
    value: u64,
});

/// What KVM tells about the MSRs of this host.
#[derive(Debug)]
pub(crate) struct HostMsrs {
    /// What it lists.
    listed: Vec<u32>,
    /// What it lists as MSRs that tell about features.
    features: Vec<u32>,
    /// `ARCH_CAPABILITIES` of a new vCPU. If KVM does not tell it, the CPU counts as one that has
    /// all weaknesses and no features.
    capabilities: u64,
}

impl HostMsrs {
    pub(crate) fn read(kvm: &Kvm) -> Result<Self, kvm_ioctls::Error> {
        let features = kvm.get_msr_feature_index_list()?.as_slice().to_vec();
        let capabilities = host_capabilities(&features, || {
            let mut msrs = entries([(ARCH_CAPABILITIES, 0)].into_iter());
            if kvm.get_msrs(&mut msrs)? != 1 {
                return Err(kvm_ioctls::Error::new(libc::EIO));
            }
            Ok(msrs.as_slice()[0].data)
        })?;
        Ok(Self {
            listed: kvm.get_msr_index_list()?.as_slice().to_vec(),
            features,
            capabilities,
        })
    }
}

/// [`HostMsrs::capabilities`] for a host with these feature MSRs. `read` reads the MSR.
fn host_capabilities<E>(features: &[u32], read: impl FnOnce() -> Result<u64, E>) -> Result<u64, E> {
    if features.contains(&ARCH_CAPABILITIES) {
        read()
    } else {
        Ok(WEAKNESSES)
    }
}

/// Which MSRs of a vCPU are saved, in the order in which they are written.
#[derive(Debug)]
pub(crate) struct MsrList {
    items: Vec<Item>,
    /// What a state can have besides them, if the value is 0 ([`NOT_NEEDED`]).
    not_needed: Vec<RangeInclusive<u32>>,
    /// `ARCH_CAPABILITIES` that a new guest would have here, if it would have the MSR.
    capabilities: Option<u64>,
    /// The bits of EFER that the guest can have. EFER itself is in the special registers, not in
    /// this list.
    usable_efer: u64,
}

/// The MSRs of a saved state, compared with an [`MsrList`].
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Sorted {
    /// What can be written, in the order of the list.
    pub msrs: Vec<Msr>,
    /// What the list has and the state lacks.
    pub missing: Vec<u32>,
    /// What the state has and this host does not need ([`NOT_NEEDED`]), in ascending order.
    pub left_out: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Item {
    index: u32,
    /// Whether every saved state has it, because the CPUID offers its feature or Linux 6.12
    /// lists it. A state from an older kernel can lack what only a newer KVM lists.
    required: bool,
    /// Whether KVM does not list it. It may refuse the MSR then.
    unlisted: bool,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Register {
    Eax,
    Ebx,
    Ecx,
    Edx,
}

/// The register of a CPUID leaf, or 0 if the guest does not have the leaf.
pub(super) fn cpuid_register(cpuid: &CpuId, function: u32, index: u32, register: Register) -> u32 {
    let mut leaves = cpuid.as_slice().iter();
    let leaf = leaves.find(|l| l.function == function && l.index == index);
    leaf.map_or(0, |l| match register {
        Register::Eax => l.eax,
        Register::Ebx => l.ebx,
        Register::Ecx => l.ecx,
        Register::Edx => l.edx,
    })
}

/// The MSRs that a guest with this CPUID can use. `bit` tells whether the CPUID has a bit.
///
/// `TSX_CTRL` depends on another MSR, so [`check_tsx_ctrl`] handles it.
#[expect(
    clippy::single_range_in_vec_init,
    reason = "a list of ranges can have a single one"
)]
fn of_features(bit: &impl Fn(u32, u32, Register, u32) -> bool, cpuid: &CpuId) -> Vec<u32> {
    // Linux 6.12 does not list DEBUGCTL.
    let mut msrs = vec![DEBUGCTL];
    let mut add = |offered: bool, ranges: &[RangeInclusive<u32>]| {
        if offered {
            msrs.extend(ranges.iter().cloned().flatten());
        }
    };
    let one = |index: u32| [index..=index];
    // SYSENTER.
    add(bit(1, 0, Register::Edx, 11), &[0x174..=0x176]);
    // SYSCALL and KERNEL_GS_BASE belong to the long mode.
    let long_mode = bit(0x8000_0001, 0, Register::Edx, 29);
    add(
        long_mode,
        &[0xc000_0081..=0xc000_0084, 0xc000_0102..=0xc000_0102],
    );
    add(bit(1, 0, Register::Edx, 16), &one(PAT));
    // TSC_AUX: RDTSCP or RDPID.
    let tsc_aux = bit(0x8000_0001, 0, Register::Edx, 27) || bit(7, 0, Register::Ecx, 22);
    add(tsc_aux, &one(0xc000_0103));
    // Its bits are in different leaves for Intel and AMD. IBPB, bit 12 of AMD, does not belong
    // to it.
    let spec_ctrl = [26, 27, 31]
        .map(|b| bit(7, 0, Register::Edx, b))
        .contains(&true)
        || [14, 15, 24]
            .map(|b| bit(0x8000_0008, 0, Register::Ebx, b))
            .contains(&true);
    add(spec_ctrl, &one(0x48));
    add(bit(0x8000_0008, 0, Register::Ebx, 25), &one(VIRT_SPEC_CTRL));
    add(bit(7, 0, Register::Ebx, 1), &one(TSC_ADJUST));
    // BNDCFGS of MPX.
    add(bit(7, 0, Register::Ebx, 14), &one(0xd90));
    add(bit(7, 0, Register::Ecx, 5), &one(UMWAIT_CONTROL));
    add(bit(7, 0, Register::Edx, 29), &one(ARCH_CAPABILITIES));
    add(bit(1, 0, Register::Ecx, 15), &one(PERF_CAPABILITIES));
    add(bit(0xd, 1, Register::Eax, 3), &one(XSS));
    add(bit(0xd, 1, Register::Eax, 4), &[XFD..=XFD_ERR]);
    add(bit(1, 0, Register::Edx, 12), &MTRRS);
    // MCG_STATUS and MCG_CTL come with the banks.
    let machine_check = bit(1, 0, Register::Edx, 7) && bit(1, 0, Register::Edx, 14);
    add(
        machine_check,
        &[0x17a..=0x17b, MACHINE_CHECK_BANKS, MACHINE_CHECK_CONTROLS],
    );
    // The performance counters of Intel: at most 8 general and 3 fixed ones, as in the list
    // of Linux 6.12.
    let counters = cpuid_register(cpuid, 0xa, 0, Register::Eax);
    let (version, general) = (counters & 0xff, (counters >> 8 & 0xff).min(8));
    let fixed = (cpuid_register(cpuid, 0xa, 0, Register::Edx) & 0x1f).min(3);
    // The counters and what they count.
    for i in 0..if version >= 1 { general } else { 0 } {
        add(true, &[0xc1 + i..=0xc1 + i, 0x186 + i..=0x186 + i]);
    }
    for i in 0..if version >= 2 { fixed } else { 0 } {
        add(true, &one(0x309 + i));
    }
    add(version >= 2, &[0x38d..=0x38f]);
    msrs
}

/// Fails if `TSX_CTRL` is missing although `ARCH_CAPABILITIES` tells the guest that it exists.
fn check_tsx_ctrl(msrs: &[Msr]) -> Result<(), StateError> {
    let offered = |msr: &Msr| msr.index == ARCH_CAPABILITIES && msr.value >> 7 & 1 == 1;
    if msrs.iter().any(offered) && !msrs.iter().any(|msr| msr.index == TSX_CTRL) {
        return Err(StateError::MissingMsr(TSX_CTRL));
    }
    Ok(())
}

impl MsrList {
    /// `cpuid` belongs to the guest. `offered` is what it would get here if it had no saved one.
    pub(crate) fn new(host: &HostMsrs, cpuid: &CpuId, offered: &CpuId) -> Self {
        let HostMsrs {
            listed,
            features,
            capabilities,
        } = host;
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
        // No bit of the CPUID belongs to these. Linux 6.12 lists them, some only for one vendor.
        let is_important = |index: u32| match index {
            // MISC_FEATURES_ENABLES, POWER_CTL.
            FEATURE_CONTROL | BIOS_SIGN_ID | PLATFORM_INFO | 0x140 | 0x1fc => true,
            // MISC_ENABLE, MCG_EXT_CTL, HWCR.
            0x1a0 | 0x4d0 | 0xc001_0015 => true,
            // Paravirtual features of KVM.
            0x4b56_4d01..=0x4b56_4d07 => true,
            _ => false,
        };
        let important = listed.iter().map(|&i| (i, is_important(i)));
        let mut items: BTreeMap<u32, bool> = important.collect();
        // The only feature MSR that a guest can write and KVM does not list.
        if features.contains(&DE_CFG) {
            items.insert(DE_CFG, false);
        }
        // The guest sees the features, so these are needed even if KVM does not list them.
        items.extend(of_features(&bit, cpuid).into_iter().map(|i| (i, true)));
        items.retain(|i, _| is_usable(*i) && !is_excluded(*i));
        let mut items: Vec<_> = items
            .into_iter()
            .map(|(index, required)| Item {
                index,
                required,
                unlisted: !listed.contains(&index),
            })
            .collect();
        items.sort_by_key(|item| step(item.index));
        let offers_capabilities = cpuid_register(offered, 7, 0, Register::Edx) >> 29 & 1 == 1;
        let not_needed = NOT_NEEDED.iter().filter(|m| {
            let has_feature = |(leaf, register, number)| bit(leaf, 0, register, number);
            has_vendor(cpuid, b"GenuineIntel") && !m.without.is_some_and(has_feature)
        });
        Self {
            items,
            not_needed: not_needed.map(|m| m.msrs.clone()).collect(),
            capabilities: offers_capabilities.then_some(*capabilities),
            usable_efer: efer::usable_bits(cpuid),
        }
    }

    /// Reads all of them.
    pub(super) fn read(&self, fd: &VcpuFd) -> Result<Vec<Msr>, StateError> {
        let indices: Vec<_> = self.items.iter().map(|item| item.index).collect();
        let msrs = read(fd, &indices)?;
        check_tsx_ctrl(&msrs)?;
        Ok(msrs)
    }

    /// Whether a guest cannot notice that this host lacks the MSR.
    fn can_be_left_out(&self, msr: &Msr) -> bool {
        msr.value == 0 && self.not_needed.iter().any(|m| m.contains(&msr.index))
    }

    /// Checks that `msrs` are the MSRs of this list, and puts them into its order.
    pub(super) fn sort(&self, msrs: &[Msr]) -> Result<Sorted, StateError> {
        let mut values = BTreeMap::new();
        for msr in msrs {
            let is_listed = self.items.iter().any(|item| item.index == msr.index);
            if !is_listed && !self.can_be_left_out(msr) {
                return Err(StateError::UnknownMsr(msr.index));
            }
            if values.insert(msr.index, msr.value).is_some() {
                return Err(StateError::RepeatedMsr(msr.index));
            }
        }
        let mut sorted = Vec::with_capacity(values.len());
        let mut missing = Vec::new();
        for &Item {
            index, required, ..
        } in &self.items
        {
            match values.remove(&index) {
                Some(value) => sorted.push(Msr { index, value }),
                None if required => return Err(StateError::MissingMsr(index)),
                None => missing.push(index),
            }
        }
        check_tsx_ctrl(&sorted)?;
        Ok(Sorted {
            msrs: sorted,
            missing,
            left_out: values.into_keys().collect(),
        })
    }

    /// Those of `msrs` that this host may refuse, although the CPUID of the guest fits: what
    /// tells the features of the CPU, and what KVM does not list. The order stays the same.
    pub(super) fn uncertain(&self, msrs: &[Msr]) -> Vec<Msr> {
        let is_unlisted = |index| self.items.iter().any(|i| i.index == index && i.unlisted);
        let uncertain = |msr: &&Msr| step(msr.index) == 0 || is_unlisted(msr.index);
        msrs.iter().filter(uncertain).copied().collect()
    }

    /// Fails if the guest cannot have this EFER.
    pub(super) fn check_efer(&self, registers: &kvm_sregs2) -> Result<(), StateError> {
        efer::check(registers, self.usable_efer)
    }

    /// Fails if the guest expects features in `ARCH_CAPABILITIES` that this host does not have, or
    /// does not know about its weaknesses. KVM accepts every value, and a vCPU whose CPUID lacks
    /// the MSR does not tell what the host has.
    pub(super) fn check_capabilities(&self, msrs: &[Msr]) -> Result<(), StateError> {
        let saved = msrs.iter().find(|msr| msr.index == ARCH_CAPABILITIES);
        let (saved, host) = match (saved, self.capabilities) {
            (None, None) => return Ok(()),
            // A guest without the MSR knows about nothing.
            (saved, host) => (saved.map_or(0, |msr| msr.value), host.unwrap_or(0)),
        };
        compare_capabilities(saved, host)
    }
}

/// `vendor` is as a program finds it, so the registers have its parts in another order.
pub(super) fn has_vendor(cpuid: &CpuId, vendor: &[u8; 12]) -> bool {
    let registers = [Register::Ebx, Register::Edx, Register::Ecx];
    let found = registers.map(|register| cpuid_register(cpuid, 0, 0, register).to_le_bytes());
    found.as_flattened() == vendor
}

fn compare_capabilities(saved: u64, host: u64) -> Result<(), StateError> {
    if saved & !host & !WEAKNESSES & !SKIP_L1DFL_VMENTRY != 0 {
        return Err(StateError::OtherFeatures(ARCH_CAPABILITIES));
    }
    if host & !saved & WEAKNESSES != 0 {
        return Err(StateError::UnknownWeakness(ARCH_CAPABILITIES));
    }
    Ok(())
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

/// Those of `msrs` that tell a guest about its CPU, and that it cannot change. They belong to its
/// CPUID, also after a reset (S-V1). `FEATURE_CONTROL` and `DE_CFG` are missing here, because a guest
/// can write them.
pub(super) fn features(msrs: &[Msr]) -> Vec<Msr> {
    let is_fixed = |index| step(index) == 0 && ![FEATURE_CONTROL, DE_CFG].contains(&index);
    let fixed = msrs.iter().filter(|msr| is_fixed(msr.index));
    fixed.copied().collect()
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

    fn item(index: u32, required: bool) -> Item {
        Item {
            index,
            required,
            unlisted: false,
        }
    }

    /// For a host with these lists, and a guest whose CPUID is as here.
    fn new_list(listed: &[u32], features: &[u32], cpuid: &CpuId) -> MsrList {
        let host = HostMsrs {
            listed: listed.to_vec(),
            features: features.to_vec(),
            capabilities: 0,
        };
        MsrList::new(&host, cpuid, cpuid)
    }

    fn list_of(items: Vec<Item>) -> MsrList {
        MsrList {
            items,
            not_needed: vec![],
            capabilities: None,
            usable_efer: 0,
        }
    }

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
        let saved = |index: u32| vcpu.msrs().items.iter().any(|item| item.index == index);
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
        let list = new_list(listed, features, &cpuid).items;
        let mut indices: Vec<_> = list.iter().map(|item| item.index).collect();
        // Every guest has this one.
        let always = indices.iter().position(|i| *i == DEBUGCTL).unwrap();
        indices.remove(always);
        indices
    }

    /// A kernel that does not list an MSR must not make it disappear from the state.
    #[test]
    fn msrs_of_visible_features_are_required_even_if_kvm_does_not_list_them() {
        let cases: [(u32, u32, [u32; 4], &[u32]); 17] = [
            (1, 0, [0, 0, 0, 1 << 11], &[0x174, 0x175, 0x176]),
            (1, 0, [0, 0, 0, 1 << 16], &[PAT]),
            (1, 0, [0, 0, 1 << 15, 0], &[PERF_CAPABILITIES]),
            (7, 0, [0, 1 << 1, 0, 0], &[TSC_ADJUST]),
            (7, 0, [0, 1 << 14, 0, 0], &[0xd90]),
            (7, 0, [0, 0, 1 << 22, 0], &[0xc000_0103]),
            (7, 0, [0, 0, 0, 1 << 26], &[0x48]),
            (7, 0, [0, 0, 0, 1 << 27], &[0x48]),
            (7, 0, [0, 0, 0, 1 << 31], &[0x48]),
            (7, 0, [0, 0, 0, 1 << 29], &[ARCH_CAPABILITIES]),
            (0x8000_0001, 0, [0, 0, 0, 1 << 27], &[0xc000_0103]),
            (
                0x8000_0001,
                0,
                [0, 0, 0, 1 << 29],
                &[
                    0xc000_0081,
                    0xc000_0082,
                    0xc000_0083,
                    0xc000_0084,
                    0xc000_0102,
                ],
            ),
            // IBPB has only PRED_CMD, which has no state. Some CPUs of AMD have nothing more.
            (0x8000_0008, 0, [0, 1 << 12, 0, 0], &[]),
            (0x8000_0008, 0, [0, 1 << 14, 0, 0], &[0x48]),
            (0x8000_0008, 0, [0, 1 << 15, 0, 0], &[0x48]),
            (0x8000_0008, 0, [0, 1 << 24, 0, 0], &[0x48]),
            (0x8000_0008, 0, [0, 1 << 25, 0, 0], &[VIRT_SPEC_CTRL]),
        ];
        for (function, index, [eax, ebx, ecx, edx], expected) in cases {
            let leaf = kvm_cpuid_entry2 {
                function,
                index,
                eax,
                ebx,
                ecx,
                edx,
                ..Default::default()
            };
            let cpuid = CpuId::from_entries(&[leaf]).unwrap();
            let list = new_list(&[], &[], &cpuid).items;
            assert!(list.iter().all(|item| item.required));
            let indices = list.iter().map(|item| item.index);
            let indices: Vec<_> = indices.filter(|i| *i != DEBUGCTL).collect();
            assert_eq!(indices, expected, "{function:#x}");
        }
    }

    #[test]
    fn a_feature_whose_msr_kvm_refuses_makes_saving_fail() {
        // Stands for an MSR that this kernel does not have.
        const UNKNOWN: u32 = 0x1234;
        let vm = super::super::tests::vm();
        let vcpu = vm.create_vcpus().unwrap().remove(0);
        let mut list = list_of(vec![]);
        assert_eq!(list.read(vcpu.fd()), Ok(vec![]));
        for index in [PAT, UNKNOWN] {
            list.items.push(item(index, true));
        }
        assert_eq!(list.read(vcpu.fd()), Err(StateError::ReadMsr(UNKNOWN)));
    }

    #[test]
    fn tsx_ctrl_is_required_if_the_guest_has_it() {
        let msr = |index, value| Msr { index, value };
        let list = list_of(vec![item(ARCH_CAPABILITIES, true), item(TSX_CTRL, false)]);
        let without = msr(ARCH_CAPABILITIES, !(1 << 7));
        let with = msr(ARCH_CAPABILITIES, 1 << 7);
        let sorted = |msrs, missing| {
            Ok(Sorted {
                msrs,
                missing,
                left_out: vec![],
            })
        };
        assert_eq!(list.sort(&[without]), sorted(vec![without], vec![TSX_CTRL]));
        assert_eq!(list.sort(&[with]), Err(StateError::MissingMsr(TSX_CTRL)));
        let both = vec![with, msr(TSX_CTRL, 0)];
        assert_eq!(list.sort(&both), sorted(both, vec![]));

        // If KVM offers it but does not list it, saving fails.
        let vm = super::super::tests::vm();
        let vcpu = vm.create_vcpus().unwrap().remove(0);
        write(vcpu.fd(), &[with]).unwrap();
        let list = list_of(vec![item(ARCH_CAPABILITIES, true)]);
        let error = StateError::MissingMsr(TSX_CTRL);
        assert_eq!(list.read(vcpu.fd()), Err(error));
    }

    #[test]
    fn the_counters_that_the_guest_has_are_required() {
        let required = |eax, edx| {
            let leaf = kvm_cpuid_entry2 {
                function: 0xa,
                eax,
                edx,
                ..Default::default()
            };
            let cpuid = CpuId::from_entries(&[leaf]).unwrap();
            let list = new_list(&[], &[], &cpuid).items;
            let required = list.iter().filter(|i| i.required && i.index != DEBUGCTL);
            required.map(|item| item.index).collect::<Vec<_>>()
        };
        assert_eq!(required(0, 0), []);
        assert_eq!(required(2 << 8 | 1, 0), [0xc1, 0xc2, 0x186, 0x187]);
        let expected = [0xc1, 0x186, 0x309, 0x30a, 0x38d, 0x38e, 0x38f];
        assert_eq!(required(1 << 8 | 2, 2), expected);
        // Newer CPUs have more than Linux 6.12 lists.
        assert_eq!(required(10 << 8 | 5, 4).len(), 8 + 8 + 3 + 3);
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
        assert_eq!(list(&[], &[], &[basic]).len(), 5 * 32 + 2);
    }

    #[test]
    fn what_a_host_may_refuse_is_written_early() {
        const SYSENTER_CS: u32 = 0x174;
        let listed = [
            SYSENTER_CS,
            FEATURE_CONTROL,
            BIOS_SIGN_ID,
            PLATFORM_INFO,
            0x480,
        ];
        let features = kvm_cpuid_entry2 {
            function: 1,
            ecx: 1 << 5,            // VMX
            edx: 1 << 11 | 1 << 16, // SYSENTER, PAT
            ..Default::default()
        };
        let cpuid = CpuId::from_entries(&[features]).unwrap();
        let list = new_list(&listed, &[DE_CFG], &cpuid);
        let msrs = list.items.iter().map(|item| Msr {
            index: item.index,
            value: 0,
        });
        let msrs: Vec<_> = msrs.collect();
        let early = list.uncertain(&msrs);
        // KVM lists the others. The first ones are those that others depend on.
        let expected = [
            FEATURE_CONTROL,
            BIOS_SIGN_ID,
            PLATFORM_INFO,
            0x480,
            DE_CFG,
            0x175,
            0x176,
            DEBUGCTL,
            PAT,
        ];
        assert_eq!(
            early.iter().map(|msr| msr.index).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(msrs.len(), expected.len() + 1);
    }

    #[test]
    fn only_msrs_that_another_kernel_may_lack_can_be_missing() {
        let list = list_of(vec![item(1, true), item(2, false)]);
        let msr = |index| Msr { index, value: 7 };
        let sorted = |msrs, missing| {
            Ok(Sorted {
                msrs,
                missing,
                left_out: vec![],
            })
        };
        assert_eq!(
            list.sort(&[msr(2), msr(1)]),
            sorted(vec![msr(1), msr(2)], vec![])
        );
        assert_eq!(list.sort(&[msr(1)]), sorted(vec![msr(1)], vec![2]));
        assert_eq!(list.sort(&[msr(2)]), Err(StateError::MissingMsr(1)));
    }

    /// The CPUID of a CPU of this vendor, with these bits of leaf 1 EDX.
    fn cpu(vendor: &[u8; 12], edx: u32) -> CpuId {
        let part = |i: usize| u32::from_le_bytes(vendor[i..i + 4].try_into().unwrap());
        let vendor = kvm_cpuid_entry2 {
            ebx: part(0),
            edx: part(4),
            ecx: part(8),
            ..Default::default()
        };
        let features = kvm_cpuid_entry2 {
            function: 1,
            edx,
            ..Default::default()
        };
        CpuId::from_entries(&[vendor, features]).unwrap()
    }

    #[test]
    fn msrs_that_no_guest_can_use_can_be_left_out() {
        const DEBUG_STORE: u32 = 1 << 21;
        const INTEL: &[u8; 12] = b"GenuineIntel";
        let without_feature = [0x3f1, 0x600];
        let always = (0xc001_0000..=0xc001_0007).chain([0xc001_0117]);
        let always: Vec<_> = always.chain(0x1db..=0x1de).collect();
        let debugctl = Msr {
            index: DEBUGCTL,
            value: 0,
        };
        // Whether a host that lists nothing takes a state with this MSR.
        let restored = |cpuid: &CpuId, index, value| {
            let list = new_list(&[], &[], cpuid);
            match list.sort(&[Msr { index, value }, debugctl]) {
                Ok(sorted) => {
                    let expected = Sorted {
                        msrs: vec![debugctl],
                        missing: vec![],
                        left_out: vec![index],
                    };
                    assert_eq!(sorted, expected);
                    true
                }
                Err(error) => {
                    assert_eq!(error, StateError::UnknownMsr(index));
                    false
                }
            }
        };
        let (intel, with_store) = (cpu(INTEL, 0), cpu(INTEL, DEBUG_STORE));
        for &index in always.iter().chain(&without_feature) {
            assert!(restored(&intel, index, 0), "{index:#x}");
            for value in [1, 1 << 63] {
                assert!(!restored(&intel, index, value), "{index:#x}");
            }
            let needs_store = without_feature.contains(&index);
            assert_eq!(restored(&with_store, index, 0), !needs_store, "{index:#x}");
            assert!(!restored(&cpu(b"AuthenticAMD", 0), index, 0), "{index:#x}");
        }
        // The neighbors, and others that some kernels do not list. The list has nothing else.
        let others = [0x1da, 0x1df, 0x3f0, 0x3f2, 0x5ff, 0x601];
        let others = others.into_iter().chain([0xc000_ffff, 0xc001_0008]);
        let others = others.chain([0xc001_0116, 0xc001_0118, 0x34, 0x1c4, 0xe1, 0x1234]);
        for index in others {
            assert!(!restored(&intel, index, 0), "{index:#x}");
        }
        let in_table: usize = NOT_NEEDED.iter().map(|m| m.msrs.clone().count()).sum();
        assert_eq!(in_table, always.len() + without_feature.len());
    }

    #[test]
    fn an_msr_that_the_host_has_is_written_also_if_it_could_be_left_out() {
        const PEBS_ENABLE: u32 = 0x3f1;
        let cpuid = cpu(b"GenuineIntel", 0);
        let list = new_list(&[PEBS_ENABLE], &[], &cpuid);
        for value in [0, 7] {
            let msrs = [PEBS_ENABLE, DEBUGCTL].map(|index| Msr { index, value });
            let mut sorted = list.sort(&msrs).unwrap();
            assert_eq!((sorted.missing, sorted.left_out), (vec![], vec![]));
            sorted.msrs.sort_by_key(|msr| msr.index);
            assert_eq!(sorted.msrs, [msrs[1], msrs[0]]);
        }
        // Twice is a mistake for every MSR.
        let twice = [0x600, 0x600].map(|index| Msr { index, value: 0 });
        assert_eq!(list.sort(&twice), Err(StateError::RepeatedMsr(0x600)));
    }

    /// Such a guest would not protect itself.
    #[test]
    fn a_guest_without_capabilities_is_compared_if_new_guests_have_them() {
        const WEAK: u64 = 1 << 19;
        let leaf = |edx| {
            let leaf = kvm_cpuid_entry2 {
                function: 7,
                edx,
                ..Default::default()
            };
            CpuId::from_entries(&[leaf]).unwrap()
        };
        let (without, with) = (leaf(0), leaf(1 << 29));
        let not_told = Err(StateError::UnknownWeakness(ARCH_CAPABILITIES));
        let missing = Err(StateError::OtherFeatures(ARCH_CAPABILITIES));
        for (capabilities, saved, offered, expected) in [
            (WEAK, None, &with, not_told.clone()),
            (WEAK, None, &without, Ok(())),
            (1 << 5, None, &with, Ok(())),
            (WEAK, Some(WEAK), &with, Ok(())),
            (WEAK, Some(0), &with, not_told),
            (0, Some(1 << 5), &with, missing.clone()),
            // The guest has the MSR, but a new one would not.
            (WEAK, Some(1 << 5), &without, missing),
        ] {
            let host = HostMsrs {
                listed: vec![],
                features: vec![],
                capabilities,
            };
            let saved = saved.map(|value| Msr {
                index: ARCH_CAPABILITIES,
                value,
            });
            let list = MsrList::new(&host, &without, offered);
            let result = list.check_capabilities(saved.as_slice());
            assert_eq!(result, expected, "{:x?}", (capabilities, saved));
        }
    }

    #[test]
    fn a_host_that_does_not_tell_its_capabilities_has_all_weaknesses() {
        let unlisted = host_capabilities(&[PAT], || -> Result<u64, ()> { panic!("a read") });
        assert_eq!(unlisted, Ok(WEAKNESSES));
        let listed = [PAT, ARCH_CAPABILITIES];
        assert_eq!(
            host_capabilities(&listed, || Ok::<_, ()>(1 << 5)),
            Ok(1 << 5)
        );
        assert_eq!(
            host_capabilities(&listed, || Err("no value")),
            Err("no value")
        );
    }

    /// What KVM tells without a vCPU is what a new vCPU has. A vCPU does not tell it if its CPUID
    /// lacks the MSR.
    #[test]
    fn a_new_vcpu_has_the_capabilities_of_the_host() {
        let host = HostMsrs::read(&kvm_ioctls::Kvm::new().unwrap()).unwrap();
        let vm = super::super::tests::vm();
        let vcpu = vm.create_vcpus().unwrap().remove(0);
        let index = ARCH_CAPABILITIES;
        println!("{:#x}", host.capabilities);
        if vcpu.msrs().items.iter().any(|item| item.index == index) {
            let value = host.capabilities;
            assert_eq!(vcpu.msrs().capabilities, Some(value));
            assert_eq!(read(vcpu.fd(), &[index]), Ok(vec![Msr { index, value }]));
        } else {
            println!("NOT TESTED, this host does not show the MSR");
            assert_eq!(vcpu.msrs().capabilities, None);
        }
    }

    #[test]
    fn a_guest_may_know_fewer_features_and_more_weaknesses() {
        let fit = compare_capabilities;
        let missing = Err(StateError::OtherFeatures(ARCH_CAPABILITIES));
        let not_told = Err(StateError::UnknownWeakness(ARCH_CAPABILITIES));
        // A feature that the host has not.
        const FEATURE: u64 = 1 << 5;
        for bits in [FEATURE, 1 << 63] {
            assert_eq!(fit(0, bits), Ok(()));
            assert_eq!(fit(bits, bits), Ok(()));
            assert_eq!(fit(bits, 0), missing);
        }
        // RSBA and RRSBA: returns may be predicted from elsewhere.
        for bit in [1 << 2, 1 << 19] {
            assert_eq!(fit(FEATURE, FEATURE | bit), not_told);
            assert_eq!(fit(FEATURE | bit, FEATURE | bit), Ok(()));
            assert_eq!(fit(FEATURE | bit, FEATURE), Ok(()));
        }
        assert_eq!(fit(SKIP_L1DFL_VMENTRY, 0), Ok(()));
        assert_eq!(fit(0, SKIP_L1DFL_VMENTRY), Ok(()));
    }
}
