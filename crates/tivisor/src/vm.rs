//! Creation of a VM in the order that KVM requires (1.1, S-G2).

use std::fmt;
use std::sync::Arc;

use kvm_bindings::{CpuId, KVM_MAX_CPUID_ENTRIES, kvm_userspace_memory_region};
use kvm_ioctls::VmFd;

use crate::cpuid;
use crate::host::Host;
use crate::memory::RamRegion;
use crate::vcpu::Vcpu;

/// Identity map page and TSS region (S-M1).
///
/// KVM uses them on Intel hosts without unrestricted guest mode. They are always
/// reserved, right after the MSI address range (0xFEE00000-0xFEEFFFFF) and before
/// the UEFI variable device (0xFEF10000).
const IDENTITY_MAP_ADDRESS: u64 = 0xfef0_0000;
const TSS_ADDRESS: usize = 0xfef0_1000;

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
    /// The range is not inside guest RAM.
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
            Self::AllocateRam(e) => Some(e),
            Self::NotRam { .. } => None,
        }
    }
}

/// Adds the name of the operation to a KVM error.
pub(crate) fn kvm_error(operation: &'static str) -> impl FnOnce(kvm_ioctls::Error) -> VmError {
    move |source| VmError::Kvm { operation, source }
}

/// What must live as long as any file descriptor of the VM.
///
/// Fields drop in this order: the VM is closed before its RAM is unmapped.
#[derive(Debug)]
struct VmResources {
    fd: VmFd,
    ram: Vec<RamRegion>,
}

/// A VM without vCPUs.
///
/// Everything that KVM accepts only before the first vCPU exists is done here,
/// because [`VmBuilder::build`] consumes the builder.
#[derive(Debug)]
pub struct VmBuilder {
    resources: VmResources,
    supported_cpuid: CpuId,
}

impl VmBuilder {
    /// Creates the VM and reserves the addresses that KVM itself uses.
    pub fn new(host: &Host) -> Result<Self, VmError> {
        let kvm = host.kvm();
        let supported_cpuid = kvm
            .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
            .map_err(kvm_error("read the supported CPUID"))?;
        // Creation can be interrupted when the host is busy.
        let fd = loop {
            match kvm.create_vm() {
                Err(e) if e.errno() == libc::EINTR => {}
                result => break result.map_err(kvm_error("create a VM"))?,
            }
        };
        fd.set_identity_map_address(IDENTITY_MAP_ADDRESS)
            .map_err(kvm_error("set the identity map address"))?;
        fd.set_tss_address(TSS_ADDRESS)
            .map_err(kvm_error("set the TSS address"))?;
        Ok(Self {
            resources: VmResources {
                fd,
                ram: Vec::new(),
            },
            supported_cpuid,
        })
    }

    /// Adds zeroed RAM. KVM rejects overlapping and unaligned ranges.
    pub fn add_ram(&mut self, guest_address: u64, len: usize) -> Result<(), VmError> {
        let region = RamRegion::new(guest_address, len).map_err(VmError::AllocateRam)?;
        let slot = kvm_userspace_memory_region {
            slot: self.resources.ram.len() as u32,
            flags: 0,
            guest_phys_addr: region.guest_address(),
            memory_size: region.len() as u64,
            userspace_addr: region.host_address(),
        };
        // SAFETY: the address and size describe a mapping owned by `region`, which
        // is kept until every file descriptor of the VM is closed. On failure KVM
        // does not use the mapping.
        unsafe { self.resources.fd.set_user_memory_region(slot) }
            .map_err(kvm_error("register guest RAM"))?;
        self.resources.ram.push(region);
        Ok(())
    }

    /// Ends the VM-wide setup. vCPUs can be created from now on.
    pub fn build(self) -> Vm {
        Vm {
            resources: Arc::new(self.resources),
            supported_cpuid: self.supported_cpuid,
        }
    }
}

/// Keeps the VM and its RAM alive.
#[derive(Debug, Clone)]
pub(crate) struct VmKeepAlive(#[expect(dead_code, reason = "held for its drop")] Arc<VmResources>);

/// A VM whose VM-wide setup is complete.
#[derive(Debug)]
pub struct Vm {
    resources: Arc<VmResources>,
    supported_cpuid: CpuId,
}

impl Vm {
    /// Creates a vCPU whose APIC ID is `id`, with its final CPUID (S-V1).
    pub fn create_vcpu(&self, id: u32) -> Result<Vcpu, VmError> {
        let fd = self
            .resources
            .fd
            .create_vcpu(u64::from(id))
            .map_err(kvm_error("create a vCPU"))?;
        // The TSC deadline timer needs a LAPIC in KVM, which does not exist yet (S-I1).
        let cpuid = cpuid::for_vcpu(&self.supported_cpuid, id, false);
        fd.set_cpuid2(&cpuid).map_err(kvm_error("set the CPUID"))?;
        Ok(Vcpu::new(id, fd, VmKeepAlive(Arc::clone(&self.resources))))
    }

    /// Copies `data` to guest RAM. The range must be inside one RAM region.
    pub fn write_ram(&self, address: u64, data: &[u8]) -> Result<(), VmError> {
        let mut ram = self.resources.ram.iter();
        ram.find_map(|r| r.write(address, data))
            .ok_or(VmError::NotRam {
                address,
                len: data.len(),
            })
    }

    /// Fills `data` from guest RAM. The range must be inside one RAM region.
    pub fn read_ram(&self, address: u64, data: &mut [u8]) -> Result<(), VmError> {
        let len = data.len();
        let mut ram = self.resources.ram.iter();
        ram.find_map(|r| r.read(address, data))
            .ok_or(VmError::NotRam { address, len })
    }
}
