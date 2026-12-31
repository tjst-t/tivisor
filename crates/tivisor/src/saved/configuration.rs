//! What never changes while a VM exists (S-G5).

use kvm_bindings::{CpuId, KVM_MAX_CPUID_ENTRIES, kvm_cpuid_entry2};

use super::format::{codes, record};
use crate::address_map::AddressMap;
use crate::pci::{MAX_FUNCTIONS, PciSlot};
use crate::smbios::SystemIdentity;
use crate::topology::Topology;

pub(crate) const MAX_VCPUS: usize = 255;
const MAX_CPUID_ENTRIES: usize = 256;
/// KVM for the vCPU takes no more, and no other number may be in the format without a new
/// version of the section.
const _: () = assert!(MAX_CPUID_ENTRIES == KVM_MAX_CPUID_ENTRIES);

/// The configuration of a saved VM. A restored VM uses these values and does not calculate them
/// again, because a newer version could get other results (S-M1).
#[derive(Debug, Clone, PartialEq)]
pub struct Configuration {
    /// How the vCPUs form packages, cores and threads.
    pub topology: Topology,
    /// Each vCPU, in the order of the APIC IDs.
    pub vcpus: Vec<VcpuConfiguration>,
    /// The guest physical addresses.
    pub addresses: AddressMap,
    /// The PCI devices, in the order of the slots. Those that every VM of this type of machine has
    /// are not here: the host bridge, and the LPC bridge for firmware.
    pub devices: Vec<DeviceSlot>,
    /// What the guest reads about the system. It is needed for the resets after the restore.
    pub identity: SystemIdentity,
}

record!(Configuration {
    topology: Topology,
    vcpus: Vec<VcpuConfiguration> [MAX_VCPUS],
    addresses: AddressMap,
    devices: Vec<DeviceSlot> [MAX_FUNCTIONS],
    identity: SystemIdentity,
} check Configuration::check);

impl Configuration {
    /// How many bytes of RAM the VM has.
    pub fn ram(&self) -> u64 {
        let ranges = self.addresses.ram_ranges();
        ranges.iter().map(|range| range.len()).sum()
    }

    /// The slots of the root ports for hotplug, in ascending order.
    pub(crate) fn hotplug_ports(&self) -> Vec<u8> {
        let ports = self.devices.iter();
        let ports = ports.filter(|device| device.kind == DeviceKind::HotplugPort);
        ports.map(|device| device.slot.device()).collect()
    }

    fn check(&self) -> Result<(), &'static str> {
        if self.vcpus.len() as u64 != u64::from(self.topology.vcpus()) {
            return Err("the number of vCPUs");
        }
        if self.addresses.ram_ranges().is_empty() {
            return Err("there is no RAM");
        }
        // The place where a function can be behind the last port. A port for hotplug can be empty. Another
        // one with nothing behind it is not an error here, but no VM with one can be built, so the restore
        // refuses it. The same is true for more than one function behind a port for hotplug.
        let mut behind_port = None;
        for (index, device) in self.devices.iter().enumerate() {
            let slot = device.slot;
            let is_port = matches!(device.kind, DeviceKind::RootPort | DeviceKind::HotplugPort);
            let is_possible = match slot.function() {
                // Slot 0 has the host bridge.
                None => slot.device() > 0,
                Some(_) => behind_port == Some(slot) && !is_port,
            };
            let is_after_last = index == 0 || self.devices[index - 1].slot < slot;
            if !is_possible || !is_after_last {
                return Err("the slot of a device");
            }
            behind_port = match slot.function() {
                None => is_port.then(|| PciSlot::behind_port(slot.device(), 0)),
                Some(function) => Some(PciSlot::behind_port(slot.device(), function + 1)),
            };
        }
        Ok(())
    }
}

/// The configuration of one vCPU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VcpuConfiguration {
    /// All of its CPUID.
    pub cpuid: Vec<CpuidEntry>,
}

record!(VcpuConfiguration {
    cpuid: Vec<CpuidEntry> [MAX_CPUID_ENTRIES],
} check VcpuConfiguration::check);

impl VcpuConfiguration {
    /// Takes the CPUID that a vCPU has in KVM.
    pub fn new(cpuid: &CpuId) -> Self {
        let cpuid = cpuid.as_slice().iter().map(CpuidEntry::from).collect();
        Self { cpuid }
    }

    /// The CPUID for KVM. `None` if there are too many entries, which is impossible after
    /// reading a saved state.
    pub fn cpuid(&self) -> Option<CpuId> {
        let entries: Vec<_> = self.cpuid.iter().map(kvm_cpuid_entry2::from).collect();
        CpuId::from_entries(&entries).ok()
    }

    fn check(&self) -> Result<(), &'static str> {
        if self.cpuid.is_empty() {
            return Err("there is no CPUID");
        }
        let mut leaves: Vec<_> = self.cpuid.iter().map(|e| (e.function, e.index)).collect();
        leaves.sort_unstable();
        if !leaves.is_sorted_by(|a, b| a < b) {
            return Err("a CPUID leaf exists twice");
        }
        Ok(())
    }
}

/// `kvm_cpuid_entry2` without the padding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(missing_docs, reason = "the names are those of the KVM API")]
pub struct CpuidEntry {
    pub function: u32,
    pub index: u32,
    pub flags: u32,
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
}

record!(CpuidEntry {
    function: u32,
    index: u32,
    flags: u32,
    eax: u32,
    ebx: u32,
    ecx: u32,
    edx: u32,
});

impl From<&kvm_cpuid_entry2> for CpuidEntry {
    fn from(entry: &kvm_cpuid_entry2) -> Self {
        let &kvm_cpuid_entry2 {
            function,
            index,
            flags,
            eax,
            ebx,
            ecx,
            edx,
            padding: _,
        } = entry;
        Self {
            function,
            index,
            flags,
            eax,
            ebx,
            ecx,
            edx,
        }
    }
}

impl From<&CpuidEntry> for kvm_cpuid_entry2 {
    fn from(entry: &CpuidEntry) -> Self {
        let &CpuidEntry {
            function,
            index,
            flags,
            eax,
            ebx,
            ecx,
            edx,
        } = entry;
        Self {
            function,
            index,
            flags,
            eax,
            ebx,
            ecx,
            edx,
            padding: [0; 3],
        }
    }
}

/// A PCI device and its place, which never changes (S-E1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceSlot {
    /// The place.
    pub slot: PciSlot,
    /// What is there.
    pub kind: DeviceKind,
}

record!(DeviceSlot {
    slot: PciSlot,
    kind: DeviceKind,
});

/// A kind of PCI device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeviceKind {
    /// Random numbers over virtio.
    VirtioRng,
    /// A disk over virtio.
    VirtioDisk,
    /// A network interface over virtio.
    VirtioNic,
    /// A root port. The functions behind it follow in the list.
    RootPort,
    /// A root port behind which devices can come and go. If there is one now, it follows in the list.
    HotplugPort,
}

codes!(DeviceKind: u16 as "the kind of a device" {
    VirtioRng = 1,
    VirtioDisk = 2,
    VirtioNic = 3,
    RootPort = 4,
    HotplugPort = 5,
});
