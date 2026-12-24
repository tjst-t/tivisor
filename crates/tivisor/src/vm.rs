//! Creation of a VM in the order that KVM requires (1.1, S-G2).

use std::fmt;
use std::sync::{Arc, Weak};

use kvm_bindings::{
    CpuId, KVM_CAP_SPLIT_IRQCHIP, KVM_CAP_X2APIC_API, KVM_MAX_CPUID_ENTRIES,
    KVM_X2APIC_API_DISABLE_BROADCAST_QUIRK, KVM_X2APIC_API_USE_32BIT_IDS, kvm_enable_cap,
    kvm_userspace_memory_region,
};
use kvm_ioctls::{Cap, VmFd};

use crate::address_map::{AddressMap, IDENTITY_MAP, TSS};
use crate::cpuid;
use crate::host::Host;
use crate::interrupts::{Interrupts, RESERVED_GSIS};
use crate::memory::GuestMemory;
use crate::range_map::AddressRange;
use crate::topology::{Topology, TopologyError};
use crate::vcpu::Vcpu;

/// Why an operation on a VM failed.
#[derive(Debug)]
pub enum VmError {
    /// A KVM call failed.
    Kvm {
        /// The failed operation.
        operation: &'static str,
        /// The error that KVM returned.
        source: kvm_ioctls::Error,
    },
    /// Memory for guest RAM could not be allocated.
    AllocateRam(std::io::Error),
    /// The state that KVM shares with a vCPU could not be mapped.
    MapVcpu(std::io::Error),
    /// The VM cannot have these vCPUs.
    Topology(TopologyError),
    /// A thread of the VM could not be started.
    StartThread(std::io::Error),
    /// The host CPU cannot give the guest RAM or BARs at such high addresses.
    AddressTooHigh {
        /// The range that does not fit.
        range: AddressRange,
        /// Number of physical address bits that guests can use on this host.
        bits: u32,
    },
    /// A part of the range is not guest RAM.
    NotRam {
        /// Guest physical address of the range.
        address: u64,
        /// Length of the range.
        len: usize,
    },
}

impl fmt::Display for VmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kvm { operation, source } => write!(f, "cannot {operation}: {source}"),
            Self::AllocateRam(e) => write!(f, "cannot allocate guest RAM: {e}"),
            Self::MapVcpu(e) => write!(f, "cannot map the state of a vCPU: {e}"),
            Self::Topology(e) => e.fmt(f),
            Self::StartThread(e) => write!(f, "cannot start a thread: {e}"),
            Self::AddressTooHigh { range, bits } => write!(
                f,
                "RAM or BARs at {range} need more than the {bits} physical address bits of this \
                 host; give the VM less RAM"
            ),
            Self::NotRam { address, len } => {
                write!(f, "{len} bytes at {address:#x} are not inside guest RAM")
            }
        }
    }
}

impl std::error::Error for VmError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Kvm { source, .. } => Some(source),
            Self::AllocateRam(e) | Self::MapVcpu(e) | Self::StartThread(e) => Some(e),
            Self::Topology(_) | Self::AddressTooHigh { .. } | Self::NotRam { .. } => None,
        }
    }
}

/// Adds the name of the operation to a KVM error.
pub(crate) fn kvm_error(operation: &'static str) -> impl FnOnce(kvm_ioctls::Error) -> VmError {
    move |source| VmError::Kvm { operation, source }
}

/// What must live as long as any file descriptor of the VM.
///
/// Fields drop in this order: the VM is closed before its RAM is unmapped. Devices
/// can share the RAM and keep it for longer, never for less.
#[derive(Debug)]
struct VmResources {
    fd: VmFd,
    ram: Arc<GuestMemory>,
}

/// A VM without vCPUs.
///
/// Everything that KVM accepts only before the first vCPU exists is done here,
/// because [`VmBuilder::build`] consumes the builder.
#[derive(Debug)]
pub struct VmBuilder {
    resources: Arc<VmResources>,
    interrupts: Interrupts,
    supported_cpuid: CpuId,
    tsc_deadline: bool,
    topology: Topology,
    map: AddressMap,
}

impl VmBuilder {
    /// Creates the VM with zeroed RAM where `map` declares it.
    ///
    /// The configuration is checked before anything is created.
    pub fn new(host: &Host, map: &AddressMap, topology: Topology) -> Result<Self, VmError> {
        let kvm = host.kvm();
        topology
            .check(kvm.get_max_vcpus() as u32, kvm.get_max_vcpu_id() as u32)
            .map_err(VmError::Topology)?;
        let supported_cpuid = kvm
            .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
            .map_err(kvm_error("read the supported CPUID"))?;
        let ranges = map.ram_ranges();
        let bits = cpuid::physical_address_bits(&supported_cpuid);
        let used = ranges.iter().copied().chain(map.pci_windows().memory_64);
        if let Some(range) = used.into_iter().find(|r| (r.end() - 1) >> bits != 0) {
            return Err(VmError::AddressTooHigh { range, bits });
        }
        let ram = GuestMemory::new(&ranges).map_err(VmError::AllocateRam)?;
        // Creation can be interrupted when the host is busy.
        let fd = loop {
            match kvm.create_vm() {
                Err(e) if e.errno() == libc::EINTR => {}
                result => break result.map_err(kvm_error("create a VM"))?,
            }
        };
        fd.set_identity_map_address(IDENTITY_MAP.start())
            .map_err(kvm_error("set the identity map address"))?;
        fd.set_tss_address(TSS.start() as usize)
            .map_err(kvm_error("set the TSS address"))?;
        // LAPICs in KVM, the IOAPIC in the VMM (D-1).
        enable(&fd, KVM_CAP_SPLIT_IRQCHIP, RESERVED_GSIS)
            .map_err(kvm_error("enable the split irqchip"))?;
        let x2apic = KVM_X2APIC_API_USE_32BIT_IDS | KVM_X2APIC_API_DISABLE_BROADCAST_QUIRK;
        enable(&fd, KVM_CAP_X2APIC_API, x2apic.into())
            .map_err(kvm_error("enable 32-bit APIC IDs"))?;
        for (slot, (range, host_address)) in ram.host_addresses().enumerate() {
            let slot = kvm_userspace_memory_region {
                slot: slot as u32,
                flags: 0,
                guest_phys_addr: range.start(),
                memory_size: range.len(),
                userspace_addr: host_address,
            };
            // SAFETY: the address and size describe a part of the mapping owned by
            // `ram`. If this function fails, `fd` is dropped before `ram`. Otherwise
            // `VmResources` closes every descriptor of the VM first.
            unsafe { fd.set_user_memory_region(slot) }.map_err(kvm_error("register guest RAM"))?;
        }
        let ram = Arc::new(ram);
        let resources = Arc::new(VmResources { fd, ram });
        let interrupts =
            Interrupts::new(VmKeepAlive(Arc::clone(&resources))).map_err(VmError::StartThread)?;
        Ok(Self {
            resources,
            interrupts,
            supported_cpuid,
            tsc_deadline: kvm.check_extension(Cap::TscDeadlineTimer),
            topology,
            map: map.clone(),
        })
    }

    /// Ends the VM-wide setup. vCPUs can be created from now on.
    pub fn build(self) -> Vm {
        Vm {
            resources: self.resources,
            interrupts: self.interrupts,
            supported_cpuid: self.supported_cpuid,
            tsc_deadline: self.tsc_deadline,
            topology: self.topology,
            map: self.map,
        }
    }
}

/// Enables a capability of the VM that takes one argument.
fn enable(fd: &VmFd, cap: u32, argument: u64) -> Result<(), kvm_ioctls::Error> {
    fd.enable_cap(&kvm_enable_cap {
        cap,
        args: [argument, 0, 0, 0],
        ..Default::default()
    })
}

/// Keeps the VM and its RAM alive.
#[derive(Debug, Clone)]
pub(crate) struct VmKeepAlive(Arc<VmResources>);

impl VmKeepAlive {
    pub(crate) fn fd(&self) -> &VmFd {
        &self.0.fd
    }
}

/// Tells whether everything of a VM is gone, without keeping it alive.
#[derive(Debug)]
pub(crate) struct VmWatch {
    vm: Weak<VmResources>,
    ram: Weak<GuestMemory>,
}

impl VmWatch {
    /// Whether KVM has destroyed the VM and nothing can access its RAM any more.
    pub(crate) fn is_gone(&self) -> bool {
        self.vm.strong_count() == 0 && self.ram.strong_count() == 0
    }
}

/// A VM whose VM-wide setup is complete.
#[derive(Debug)]
pub struct Vm {
    resources: Arc<VmResources>,
    interrupts: Interrupts,
    supported_cpuid: CpuId,
    tsc_deadline: bool,
    topology: Topology,
    map: AddressMap,
}

impl Vm {
    /// The layout that the VM was created with.
    pub fn address_map(&self) -> &AddressMap {
        &self.map
    }

    /// For checking later that the VM is gone.
    pub(crate) fn watch(&self) -> VmWatch {
        VmWatch {
            vm: Arc::downgrade(&self.resources),
            ram: Arc::downgrade(&self.resources.ram),
        }
    }

    /// The interrupt controllers.
    pub fn interrupts(&self) -> &Interrupts {
        &self.interrupts
    }

    /// Creates all vCPUs, with their final CPUID (S-V1). This can only be done once.
    ///
    /// The guest starts on the first vCPU, whose ID is 0. The others wait until the guest
    /// sends them INIT and SIPI.
    pub fn create_vcpus(&self) -> Result<Vec<Vcpu>, VmError> {
        (0..self.topology.vcpus())
            .map(|index| self.create_vcpu(self.topology.apic_id(index)))
            .collect()
    }

    fn create_vcpu(&self, id: u32) -> Result<Vcpu, VmError> {
        let fd = self
            .resources
            .fd
            .create_vcpu(u64::from(id))
            .map_err(kvm_error("create a vCPU"))?;
        let cpuid = cpuid::for_vcpu(&self.supported_cpuid, id, &self.topology, self.tsc_deadline)
            .ok_or(kvm_ioctls::Error::new(libc::E2BIG))
            .map_err(kvm_error("build the CPUID"))?;
        fd.set_cpuid2(&cpuid).map_err(kvm_error("set the CPUID"))?;
        let vm = VmKeepAlive(Arc::clone(&self.resources));
        Vcpu::new(id, fd, vm, self.interrupts.clone())
    }

    /// The RAM, for devices.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used by the first virtio device")
    )]
    pub(crate) fn ram(&self) -> Arc<GuestMemory> {
        Arc::clone(&self.resources.ram)
    }

    /// Copies `data` to guest RAM. All of it must be RAM.
    pub fn write_ram(&self, address: u64, data: &[u8]) -> Result<(), VmError> {
        let len = data.len();
        let result = self.resources.ram.write(address, data);
        result.ok_or(VmError::NotRam { address, len })
    }

    /// Fills `data` from guest RAM. All of it must be RAM.
    pub fn read_ram(&self, address: u64, data: &mut [u8]) -> Result<(), VmError> {
        let len = data.len();
        let result = self.resources.ram.read(address, data);
        result.ok_or(VmError::NotRam { address, len })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_can_keep_the_ram() {
        let host = Host::open().unwrap();
        let map = AddressMap::direct_boot(64 << 20, host.guest_address_bits().unwrap()).unwrap();
        let vm = VmBuilder::new(&host, &map, Topology::one_package(1))
            .unwrap()
            .build();
        let ram = vm.ram();
        vm.write_ram(0x1000, &[7]).unwrap();
        drop(vm);
        let mut byte = [0];
        ram.read(0x1000, &mut byte).unwrap();
        assert_eq!(byte, [7]);
    }
}
