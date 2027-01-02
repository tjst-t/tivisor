//! Creation of a VM in the order that KVM requires (1.1, S-G2).

use std::fmt;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use kvm_bindings::{
    CpuId, KVM_CAP_EXCEPTION_PAYLOAD, KVM_CAP_SPLIT_IRQCHIP, KVM_CAP_X2APIC_API,
    KVM_CAP_X86_TRIPLE_FAULT_EVENT, KVM_MAX_CPUID_ENTRIES, KVM_MEM_READONLY,
    KVM_X2APIC_API_DISABLE_BROADCAST_QUIRK, KVM_X2APIC_API_USE_32BIT_IDS, kvm_enable_cap,
    kvm_ioeventfd, kvm_ioeventfd_flag_nr_deassign, kvm_userspace_memory_region,
};
use kvm_ioctls::{Cap, VmFd};

use crate::address_map::{AddressMap, IDENTITY_MAP, TSS};
use crate::clock::{
    self, ClockError, ClockMoment, ClockState, ClockStatus, TscFrequency, VcpuClock,
};
use crate::cpuid;
pub use crate::cpuid::{CpuidMismatch, HiddenFeature, HiddenFeatures};
use crate::host::Host;
use crate::host_files::HostFiles;
use crate::interrupts::{Interrupts, RESERVED_GSIS};
#[cfg(test)]
use crate::memory::DropHook;
use crate::memory::{CheckedAllocation, FirmwareMemory, GuestMemory, Presence, Watch};
pub use crate::memory::{
    HugePageError, HugePagePool, HugePageSize, RamAllocation, RamStatus, multiples_around,
};
use crate::pm_timer::PmTimer;
use crate::range_map::AddressRange;
use crate::saved::{Configuration, VcpuConfiguration};
use crate::topology::{Topology, TopologyError};
use crate::vcpu::Vcpu;
use crate::vcpu_state::{HostMsrs, MsrList, NewVcpus, StateError};
use crate::virtio::{Disks, Interfaces};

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
    /// All guest RAM should be allocated at once, but nobody knows whether the host has enough
    /// memory. Nothing was allocated.
    AvailableMemoryUnknown(std::io::Error),
    /// The host cannot provide the reserved pages for the guest RAM.
    HugePages(HugePageError),
    /// The VM was no longer wanted before its RAM was complete.
    Canceled,
    /// The state that KVM shares with a vCPU could not be mapped.
    MapVcpu(std::io::Error),
    /// The VM cannot have these vCPUs.
    Topology(TopologyError),
    /// A thread of the VM could not be started.
    StartThread(std::io::Error),
    /// The guest cannot use RAM or BARs at such high addresses.
    AddressTooHigh {
        /// The range that does not fit.
        range: AddressRange,
        /// Number of physical address bits that guests can use on this host. For a saved VM, it is
        /// the number that its CPUID tells the guest.
        bits: u32,
    },
    /// The vCPU with this ID cannot have the CPUID that it had when the VM was saved.
    SavedCpuid {
        /// The ID.
        vcpu: u32,
        /// What differs.
        mismatch: CpuidMismatch,
    },
    /// The vCPU with this ID cannot have the MSRs about its features that it had when the VM was
    /// saved.
    SavedFeatures {
        /// The ID.
        vcpu: u32,
        /// What is wrong.
        error: StateError,
    },
    /// The host cannot protect the image of the firmware from the guest.
    NoReadOnlyMemory,
    /// The CPU does not tell how many bits its physical addresses have. The firmware would guess.
    AddressBitsUnknown,
    /// The image of the firmware does not have the size of its place. Without firmware, the size
    /// is 0, and so is that of the place.
    FirmwareSize {
        /// Number of bytes of the image.
        len: u64,
        /// Number of bytes that it needs.
        expected: u64,
    },
    /// A part of the range is not guest RAM.
    NotRam {
        /// Guest physical address of the range.
        address: u64,
        /// Length of the range.
        len: usize,
    },
    /// There must be one value for each vCPU.
    VcpuCount {
        /// Number of vCPUs of the VM.
        vcpus: usize,
        /// Number of values that were given.
        values: usize,
    },
    /// The values belong to vCPUs of another VM, or are not in the order of the IDs.
    OtherVcpus,
    /// The state of a vCPU was read for other clocks than those that were given with it.
    OtherClocks,
}

impl fmt::Display for VmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kvm { operation, source } => write!(f, "cannot {operation}: {source}"),
            Self::AllocateRam(e) => write!(f, "cannot allocate guest RAM: {e}"),
            Self::AvailableMemoryUnknown(e) => write!(
                f,
                "cannot find out from /proc/meminfo whether the host has enough memory for the \
                 guest RAM: {e}"
            ),
            Self::HugePages(e) => e.fmt(f),
            Self::Canceled => write!(f, "the creation of the VM was canceled"),
            Self::MapVcpu(e) => write!(f, "cannot map the state of a vCPU: {e}"),
            Self::Topology(e) => e.fmt(f),
            Self::StartThread(e) => write!(f, "cannot start a thread: {e}"),
            Self::AddressTooHigh { range, bits } => write!(
                f,
                "RAM or BARs at {range} need more than the {bits} physical address bits that the \
                 guest can use on this host; give the VM less RAM"
            ),
            Self::SavedCpuid { vcpu, mismatch } => write!(f, "vCPU {vcpu}: {mismatch}"),
            Self::SavedFeatures { vcpu, error } => write!(f, "vCPU {vcpu}: {error}"),
            Self::NoReadOnlyMemory => write!(
                f,
                "this host cannot protect the firmware image from the guest \
                 (KVM_CAP_READONLY_MEM)"
            ),
            Self::AddressBitsUnknown => write!(
                f,
                "the CPU of this host does not tell the number of its physical address bits \
                 (CPUID leaf 0x80000008), which firmware needs"
            ),
            Self::FirmwareSize { len, expected } => write!(
                f,
                "the firmware image has {len} bytes, but it must have {expected}"
            ),
            Self::NotRam { address, len } => {
                write!(f, "{len} bytes at {address:#x} are not inside guest RAM")
            }
            Self::VcpuCount { vcpus, values } => {
                write!(
                    f,
                    "there are {values} values for the {vcpus} vCPUs of the VM"
                )
            }
            Self::OtherVcpus => write!(
                f,
                "the values belong to other vCPUs, or are not in the order of their IDs"
            ),
            Self::OtherClocks => write!(f, "the state of a vCPU was read for other clocks"),
        }
    }
}

impl std::error::Error for VmError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Kvm { source, .. } => Some(source),
            Self::AllocateRam(e)
            | Self::AvailableMemoryUnknown(e)
            | Self::MapVcpu(e)
            | Self::StartThread(e) => Some(e),
            Self::HugePages(e) => Some(e),
            Self::Topology(_)
            | Self::AddressTooHigh { .. }
            | Self::SavedCpuid { .. }
            | Self::SavedFeatures { .. }
            | Self::NoReadOnlyMemory
            | Self::AddressBitsUnknown
            | Self::FirmwareSize { .. }
            | Self::NotRam { .. }
            | Self::VcpuCount { .. }
            | Self::OtherVcpus
            | Self::OtherClocks
            | Self::Canceled => None,
        }
    }
}

/// Adds the name of the operation to a KVM error.
pub(crate) fn kvm_error(operation: &'static str) -> impl FnOnce(kvm_ioctls::Error) -> VmError {
    move |source| VmError::Kvm { operation, source }
}

/// The file descriptor of the VM.
#[derive(Debug)]
struct OpenVm {
    fd: VmFd,
    #[cfg(test)]
    after_close: DropHook,
}

/// What must live as long as any file descriptor of the VM.
///
/// Fields drop in this order: the VM is closed before its RAM is unmapped. Devices
/// can share the RAM and keep it for longer, never for less.
#[derive(Debug)]
struct VmResources {
    open: OpenVm,
    ram: Arc<GuestMemory>,
    /// Nothing uses it except KVM.
    #[expect(dead_code, reason = "only keeps the memory")]
    firmware: Option<FirmwareMemory>,
    /// After `open`, so that the VM is closed when this tells that it is gone.
    presence: Presence,
    /// Does not change after the setup. `None` if the host does not know it.
    tsc_frequency: Mutex<Option<TscFrequency>>,
    /// One of the clocks of the VM, which are saved and restored together (S-L1).
    pm_timer: Arc<PmTimer>,
    /// Different for all VMs of this process.
    id: u64,
}

/// What KVM offers for a new VM.
#[derive(Debug)]
struct Offer {
    supported_cpuid: CpuId,
    msrs: HostMsrs,
    tsc_deadline: bool,
}

impl Offer {
    /// Checks the topology first, because nothing else can be calculated with an impossible one.
    fn new(host: &Host, topology: &Topology) -> Result<Self, VmError> {
        let kvm = host.kvm();
        topology
            .check(kvm.get_max_vcpus() as u32, kvm.get_max_vcpu_id() as u32)
            .map_err(VmError::Topology)?;
        let supported_cpuid = host.supported_cpuid()?;
        Ok(Self {
            supported_cpuid,
            msrs: HostMsrs::read(kvm).map_err(kvm_error("list the MSRs"))?,
            tsc_deadline: kvm.check_extension(Cap::TscDeadlineTimer),
        })
    }

    /// The CPUID of a new vCPU in a VM with this layout.
    fn cpuid(&self, id: u32, topology: &Topology, map: &AddressMap) -> Result<CpuId, VmError> {
        let cpuid = new_cpuid(&self.supported_cpuid, self.tsc_deadline, id, topology, map);
        cpuid
            .ok_or(kvm_ioctls::Error::new(libc::E2BIG))
            .map_err(kvm_error("build the CPUID"))
    }

    /// Checks everything in the configuration of a saved VM that depends on this host.
    fn check_saved(&self, configuration: &Configuration) -> Result<(), VmError> {
        // Names all fields, so that none can be forgotten.
        let Configuration {
            topology,
            vcpus,
            addresses,
            // The VM does not know them.
            devices: _,
            identity: _,
        } = configuration;
        if vcpus.len() != topology.vcpus() as usize {
            return Err(VmError::VcpuCount {
                vcpus: topology.vcpus() as usize,
                values: vcpus.len(),
            });
        }
        check_addresses(addresses, &self.supported_cpuid)?;
        for (index, saved) in (0..).zip(vcpus) {
            let id = topology.apic_id(index);
            let saved = saved_cpuid(saved)?;
            cpuid::check_saved(&saved, &self.cpuid(id, topology, addresses)?)
                .map_err(|mismatch| VmError::SavedCpuid { vcpu: id, mismatch })?;
            check_addresses(addresses, &saved)?;
        }
        Ok(())
    }
}

/// The CPUID of a new vCPU on a host that supports this. `None` if it has too many entries.
///
/// The tests compare its results with those of earlier releases, because a restored VM needs the same.
pub(crate) fn new_cpuid(
    supported: &CpuId,
    tsc_deadline: bool,
    id: u32,
    topology: &Topology,
    map: &AddressMap,
) -> Option<CpuId> {
    let mut cpuid = cpuid::for_vcpu(supported, id, topology, tsc_deadline)?;
    if map.firmware().is_some() {
        cpuid::tell_uefi_address_bits(&mut cpuid);
    }
    Some(cpuid)
}

/// Checks that a guest with this CPUID can use all RAM and BARs.
fn check_addresses(map: &AddressMap, cpuid: &CpuId) -> Result<(), VmError> {
    let bits = cpuid::physical_address_bits(cpuid);
    let ranges = map.ram_ranges().into_iter();
    let mut used = ranges.chain(map.pci_windows().memory_64);
    // The number can come from a file.
    let is_too_high = |r: &AddressRange| (r.end() - 1).checked_shr(bits).unwrap_or(0) != 0;
    match used.find(is_too_high) {
        Some(range) => Err(VmError::AddressTooHigh { range, bits }),
        None => Ok(()),
    }
}

/// Checks that the image of the firmware fits exactly into the place that the layout has for it,
/// if there is one. This is the only thing that is known about an image, which is untrusted.
pub(crate) fn check_firmware(map: &AddressMap, image: &[u8]) -> Result<(), VmError> {
    let len = image.len() as u64;
    let expected = map.firmware().map_or(0, |range| range.len());
    if len != expected {
        return Err(VmError::FirmwareSize { len, expected });
    }
    Ok(())
}

fn saved_cpuid(saved: &VcpuConfiguration) -> Result<CpuId, VmError> {
    let cpuid = saved.cpuid().ok_or(kvm_ioctls::Error::new(libc::E2BIG));
    cpuid.map_err(kvm_error("build the CPUID"))
}

/// A VM without vCPUs.
///
/// Everything that KVM accepts only before the first vCPU exists is done here,
/// because [`VmBuilder::build`] consumes the builder.
#[derive(Debug)]
pub struct VmBuilder {
    resources: Arc<VmResources>,
    interrupts: Interrupts,
    offer: Offer,
    topology: Topology,
    map: AddressMap,
    ram_status: RamStatus,
    files: Arc<HostFiles>,
}

impl VmBuilder {
    /// Creates the VM with zeroed RAM where `map` declares it.
    ///
    /// The configuration is checked before anything is created.
    pub fn new(host: &Host, map: &AddressMap, topology: Topology) -> Result<Self, VmError> {
        Self::with_ram(host, map, topology, RamAllocation::default(), &|| false)
    }

    /// As `new`, with a choice how the RAM is allocated.
    ///
    /// Preparing the RAM can take long. This gives up with [`VmError::Canceled`] when
    /// `canceled` returns true, which it asks again and again until the RAM is ready.
    pub fn with_ram(
        host: &Host,
        map: &AddressMap,
        topology: Topology,
        allocation: RamAllocation,
        canceled: &dyn Fn() -> bool,
    ) -> Result<Self, VmError> {
        Self::with_firmware(host, map, topology, allocation, canceled, &[], None)
    }

    /// As `with_ram`, for a VM that starts from this image of UEFI firmware, for which `map` has a
    /// place. The guest sees it there and cannot change it. It is empty for other layouts. With
    /// `after_vm`, this waits for the pages of the previous VM ([`CheckedAllocation::after_vm`]).
    pub(crate) fn with_firmware(
        host: &Host,
        map: &AddressMap,
        topology: Topology,
        allocation: RamAllocation,
        canceled: &dyn Fn() -> bool,
        image: &[u8],
        after_vm: Option<&mut dyn FnMut()>,
    ) -> Result<Self, VmError> {
        check_firmware(map, image)?;
        let offer = Offer::new(host, &topology)?;
        check_addresses(map, &offer.supported_cpuid)?;
        let ranges = map.ram_ranges();
        let allocation = match after_vm {
            Some(tell) => {
                CheckedAllocation::after_vm(host.files(), allocation, &ranges, tell, canceled)?
            }
            None => CheckedAllocation::new(host.files(), allocation, &ranges)?,
        };
        let ram = allocation.create(&ranges)?;
        let ram_status = ram.prepare(&allocation, canceled)?;
        Self::with_prepared(host, offer, map, topology, (ram, ram_status), image)
    }

    /// Creates a VM with a saved configuration, after checking that this host can provide it
    /// (S-L2). `read` gets new RAM, and has to prepare it and to fill it with the saved content. The
    /// image is as for [`Self::with_firmware`].
    pub(crate) fn to_restore<E: From<VmError>>(
        host: &Host,
        configuration: &Configuration,
        allocation: RamAllocation,
        image: &[u8],
        read: impl FnOnce(GuestMemory, &CheckedAllocation<'_>) -> Result<(GuestMemory, RamStatus), E>,
    ) -> Result<Self, E> {
        let Configuration {
            topology,
            addresses,
            ..
        } = configuration;
        check_firmware(addresses, image)?;
        // For a new VM, the choice of the layout has checked this.
        if addresses.firmware().is_some() {
            host.check_read_only_memory()?;
        }
        let offer = Offer::new(host, topology)?;
        offer.check_saved(configuration)?;
        let ranges = addresses.ram_ranges();
        let allocation = CheckedAllocation::new(host.files(), allocation, &ranges)?;
        let ram = allocation.create(&ranges)?;
        let ram = read(ram, &allocation)?;
        Ok(Self::with_prepared(
            host, offer, addresses, *topology, ram, image,
        )?)
    }

    /// The RAM must be prepared before the memslots exist, whose pages KVM can use at once
    /// (S-M3).
    fn with_prepared(
        host: &Host,
        offer: Offer,
        map: &AddressMap,
        topology: Topology,
        (ram, ram_status): (GuestMemory, RamStatus),
        image: &[u8],
    ) -> Result<Self, VmError> {
        check_firmware(map, image)?;
        let firmware = match map.firmware() {
            Some(range) => {
                let memory = FirmwareMemory::new(image).map_err(VmError::AllocateRam)?;
                Some((range, memory))
            }
            None => None,
        };
        let kvm = host.kvm();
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
        // Without these, the state of a vCPU does not show all of its events (S-L1).
        enable(&fd, KVM_CAP_EXCEPTION_PAYLOAD, 1)
            .map_err(kvm_error("enable the details of exceptions"))?;
        enable(&fd, KVM_CAP_X86_TRIPLE_FAULT_EVENT, 1)
            .map_err(kvm_error("enable the event for triple faults"))?;
        let ram_slots = ram.host_addresses().map(|(range, host)| (range, host, 0));
        let firmware_slot = firmware.iter().map(|(range, memory)| {
            let (host, len) = memory.host_range();
            debug_assert_eq!(range.len(), len);
            (*range, host, KVM_MEM_READONLY)
        });
        for (slot, (range, host_address, flags)) in (0..).zip(ram_slots.chain(firmware_slot)) {
            let slot = kvm_userspace_memory_region {
                slot,
                flags,
                guest_phys_addr: range.start(),
                memory_size: range.len(),
                userspace_addr: host_address,
            };
            // SAFETY: the address and size describe a part of the mapping owned by `ram`, or
            // all of the one owned by `firmware`, whose size was checked. If this function
            // fails, `fd` is dropped before both. Otherwise `VmResources` closes every
            // descriptor of the VM first.
            unsafe { fd.set_user_memory_region(slot) }
                .map_err(kvm_error("register guest memory"))?;
        }
        let tsc_frequency = Mutex::new(TscFrequency::of_host(&fd)?);
        let ram = Arc::new(ram);
        let presence = Presence::default();
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let resources = Arc::new(VmResources {
            open: OpenVm {
                fd,
                #[cfg(test)]
                after_close: DropHook::default(),
            },
            ram,
            firmware: firmware.map(|(_, memory)| memory),
            presence,
            tsc_frequency,
            pm_timer: Arc::new(PmTimer::new()),
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        });
        let interrupts =
            Interrupts::new(VmKeepAlive(Arc::clone(&resources))).map_err(VmError::StartThread)?;
        Ok(Self {
            resources,
            interrupts,
            offer,
            topology,
            map: map.clone(),
            ram_status,
            files: Arc::clone(host.files()),
        })
    }

    /// Gives the guest a TSC with this frequency instead of the one of the host, for a VM that
    /// was saved ([`ClockState::tsc_khz`]).
    ///
    /// Differences up to 250 ppm are accepted without a correction (S-T2). The result tells
    /// about them. This fails if the guest cannot get the frequency.
    ///
    /// A VM with 1 kHz cannot be restored ([`ClockError::Impossible`]).
    pub fn set_tsc_khz(&mut self, khz: u32) -> Result<TscFrequency, ClockError> {
        let vm = &self.resources.open.fd;
        let mut frequency = self.resources.lock_tsc_frequency();
        let new = frequency.ok_or(ClockError::UnknownFrequency)?.set(
            vm,
            khz,
            &self.files.kvm_tolerance,
        )?;
        *frequency = Some(new);
        Ok(new)
    }

    /// Ends the VM-wide setup. vCPUs can be created from now on.
    pub fn build(self) -> Vm {
        Vm {
            resources: self.resources,
            interrupts: self.interrupts,
            offer: self.offer,
            topology: self.topology,
            map: self.map,
            ram_status: self.ram_status,
            disks: Disks::default(),
            nics: Interfaces::default(),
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

impl VmResources {
    fn lock_tsc_frequency(&self) -> std::sync::MutexGuard<'_, Option<TscFrequency>> {
        self.tsc_frequency
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Keeps the VM and its RAM alive.
#[derive(Debug, Clone)]
pub(crate) struct VmKeepAlive(Arc<VmResources>);

impl VmKeepAlive {
    pub(crate) fn fd(&self) -> &VmFd {
        &self.0.open.fd
    }

    pub(crate) fn tsc_frequency(&self) -> Option<TscFrequency> {
        *self.0.lock_tsc_frequency()
    }

    pub(crate) fn pm_timer(&self) -> &Arc<PmTimer> {
        &self.0.pm_timer
    }

    pub(crate) fn ram(&self) -> &GuestMemory {
        &self.0.ram
    }

    /// Different for all VMs of this process, also for those that no longer exist.
    pub(crate) fn id(&self) -> u64 {
        self.0.id
    }

    /// Lets KVM signal `event` when a vCPU writes to `address`, with any length, instead of
    /// stopping the vCPU. With `add` false, ends that.
    pub(crate) fn set_ioeventfd(
        &self,
        address: u64,
        event: BorrowedFd<'_>,
        add: bool,
    ) -> std::io::Result<()> {
        // `_IOW(KVMIO, 0x79, struct kvm_ioeventfd)`. The method of `VmFd` needs a type of a
        // crate that this one does not use.
        const KVM_IOEVENTFD: libc::Ioctl = 0x4040_ae79;
        const { assert!(size_of::<kvm_ioeventfd>() == 0x40) };
        let flags = if add {
            0
        } else {
            1 << kvm_ioeventfd_flag_nr_deassign
        };
        let argument = kvm_ioeventfd {
            addr: address,
            fd: event.as_raw_fd(),
            flags,
            ..Default::default()
        };
        // SAFETY: the kernel only reads the argument, which has the size that the number of
        // the operation says. It takes its own reference to `event`.
        let result = unsafe { libc::ioctl(self.0.open.fd.as_raw_fd(), KVM_IOEVENTFD, &argument) };
        if result < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Tells whether everything of a VM is gone, without keeping it alive.
#[derive(Debug)]
pub(crate) struct VmWatch {
    vm: Watch,
    ram: Watch,
}

impl VmWatch {
    /// Whether the VM is closed and its RAM is unmapped.
    pub(crate) fn is_gone(&self) -> bool {
        self.vm.is_gone() && self.ram.is_gone()
    }
}

/// A VM whose VM-wide setup is complete.
#[derive(Debug)]
pub struct Vm {
    resources: Arc<VmResources>,
    interrupts: Interrupts,
    offer: Offer,
    topology: Topology,
    map: AddressMap,
    ram_status: RamStatus,
    disks: Disks,
    nics: Interfaces,
}

impl Vm {
    /// The layout that the VM was created with.
    pub fn address_map(&self) -> &AddressMap {
        &self.map
    }

    pub(crate) fn topology(&self) -> &Topology {
        &self.topology
    }

    /// The disks that have a device in this VM.
    pub(crate) fn disks(&self) -> &Disks {
        &self.disks
    }

    /// The network interfaces that have a device in this VM.
    pub(crate) fn nics(&self) -> &Interfaces {
        &self.nics
    }

    /// Which 2 MiB pages the RAM had when it was allocated, and how much of it was checked.
    pub fn ram_status(&self) -> &RamStatus {
        &self.ram_status
    }

    /// For checking later that the VM is gone.
    pub(crate) fn watch(&self) -> VmWatch {
        VmWatch {
            vm: self.resources.presence.watch(),
            ram: self.resources.ram.watch(),
        }
    }

    /// The interrupt controllers.
    pub fn interrupts(&self) -> &Interrupts {
        &self.interrupts
    }

    /// Creates all vCPUs, with their final CPUID (S-V1) and one clock (S-T1). This can only be
    /// done once.
    ///
    /// The clock is not common on every host. [`Self::clock_status`] tells it. The guest works
    /// in any case.
    ///
    /// The guest starts on the first vCPU, whose ID is 0. The others wait until the guest
    /// sends them INIT and SIPI.
    pub fn create_vcpus(&self) -> Result<Vec<Vcpu>, VmError> {
        self.create_vcpus_with(|_| {})
    }

    /// Tests can use `created`, which gets each vCPU at once, to disturb the clocks.
    pub(crate) fn create_vcpus_with(
        &self,
        mut created: impl FnMut(&Vcpu),
    ) -> Result<Vec<Vcpu>, VmError> {
        let vcpus = (0..self.topology.vcpus())
            .map(|index| {
                let id = self.topology.apic_id(index);
                let cpuid = self.offer.cpuid(id, &self.topology, &self.map)?;
                self.create_vcpu(id, &cpuid, &cpuid)
            })
            .map(|vcpu| vcpu.inspect(&mut created))
            .collect::<Result<Vec<_>, _>>()?;
        clock::unify(&self.resources.open.fd, &vcpus)?;
        Ok(vcpus)
    }

    /// Whether the vCPUs share one clock now. `vcpus` are the results of [`Vcpu::clock`] for all
    /// vCPUs, in the order of their IDs. Anything else is an error, because the clock of a
    /// forgotten vCPU could be different.
    pub fn clock_status(&self, vcpus: &[VcpuClock]) -> Result<ClockStatus, VmError> {
        self.check_vcpus(vcpus)?;
        let offsets: Vec<u64> = vcpus.iter().map(|vcpu| vcpu.tsc_offset).collect();
        ClockStatus::read(&self.resources.open.fd, &offsets)
    }

    /// As `clock_status`, for all vCPUs, which have not run yet.
    pub(crate) fn initial_clock_status(&self, vcpus: &[Vcpu]) -> Result<ClockStatus, VmError> {
        let offsets: Result<Vec<_>, _> = vcpus.iter().map(Vcpu::tsc_offset).collect();
        ClockStatus::read(&self.resources.open.fd, &offsets?)
    }

    /// As [`Self::create_vcpus`], for vCPUs that get a saved state (S-L2).
    pub fn create_vcpus_to_restore(&self) -> Result<NewVcpus, VmError> {
        Ok(NewVcpus::new(self.create_vcpus()?))
    }

    /// As [`Self::create_vcpus_to_restore`], with the CPUID that each vCPU had when it was saved.
    /// [`VmBuilder::to_restore`] has checked it.
    pub(crate) fn create_saved_vcpus(
        &self,
        saved: &[VcpuConfiguration],
    ) -> Result<NewVcpus, VmError> {
        Ok(NewVcpus::new(self.create_vcpus_as_saved(saved)?))
    }

    /// As [`Self::create_vcpus`], but for the reset of a VM that was restored once: it keeps the
    /// CPUID of the saved data (S-G5).
    pub(crate) fn create_vcpus_as_saved(
        &self,
        saved: &[VcpuConfiguration],
    ) -> Result<Vec<Vcpu>, VmError> {
        let create = |(index, saved): (u32, &VcpuConfiguration)| {
            let id = self.topology.apic_id(index);
            let saved = saved_cpuid(saved)?;
            let offered = self.offer.cpuid(id, &self.topology, &self.map)?;
            let vcpu = self.create_vcpu(id, &saved, &offered)?;
            let now = vcpu.fd().get_cpuid2(KVM_MAX_CPUID_ENTRIES);
            cpuid::check_kept(&saved, &now.map_err(kvm_error("read the CPUID"))?)
                .map_err(|mismatch| VmError::SavedCpuid { vcpu: id, mismatch })?;
            Ok(vcpu)
        };
        let vcpus: Vec<_> = (0..).zip(saved).map(create).collect::<Result<_, _>>()?;
        clock::unify(&self.resources.open.fd, &vcpus)?;
        Ok(vcpus)
    }

    /// `offered` is the CPUID that this vCPU would get if it had no saved one.
    fn create_vcpu(&self, id: u32, cpuid: &CpuId, offered: &CpuId) -> Result<Vcpu, VmError> {
        let fd = self
            .resources
            .open
            .fd
            .create_vcpu(u64::from(id))
            .map_err(kvm_error("create a vCPU"))?;
        fd.set_cpuid2(cpuid).map_err(kvm_error("set the CPUID"))?;
        let vm = VmKeepAlive(Arc::clone(&self.resources));
        let msrs = MsrList::new(&self.offer.msrs, cpuid, offered);
        Vcpu::new(id, fd, vm, self.interrupts.clone(), msrs)
    }

    /// The TSC frequency of all vCPUs. `None` if the TSC of the host was not stable when the VM
    /// was created. Such a VM cannot be saved (S-T2).
    pub fn tsc_frequency(&self) -> Option<TscFrequency> {
        *self.resources.lock_tsc_frequency()
    }

    /// Reads all clocks for one moment (S-L1). `vcpus` are the results of [`Vcpu::clock`] for all
    /// vCPUs, in the order of their IDs. The vCPUs must be stopped since then.
    ///
    /// The clocks go on after that. [`Vcpu::state_since`] needs the moment.
    pub fn clocks(&self, vcpus: Vec<VcpuClock>) -> Result<(ClockState, ClockMoment), ClockError> {
        self.check_vcpus(&vcpus)?;
        clock::read(&self.keep_alive(), vcpus)
    }

    fn check_vcpus(&self, clocks: &[VcpuClock]) -> Result<(), VmError> {
        let vcpus = self.topology.vcpus();
        if clocks.len() != vcpus as usize {
            return Err(VmError::VcpuCount {
                vcpus: vcpus as usize,
                values: clocks.len(),
            });
        }
        let ids = (0..vcpus).map(|index| self.topology.apic_id(index));
        let mut pairs = ids.zip(clocks);
        if !pairs.all(|(id, clock)| (clock.vm, clock.vcpu) == (self.resources.id, id)) {
            return Err(VmError::OtherVcpus);
        }
        Ok(())
    }

    /// Changes what is known about the frequency, but not the frequency. `None` is known about
    /// a host whose TSC is not stable.
    #[cfg(test)]
    pub(crate) fn pretend_tsc_frequency(&self, frequency: Option<TscFrequency>) {
        *self.resources.lock_tsc_frequency() = frequency;
    }

    /// Keeps the VM alive for a device that uses its descriptor.
    pub(crate) fn keep_alive(&self) -> VmKeepAlive {
        VmKeepAlive(Arc::clone(&self.resources))
    }

    /// The RAM, for devices.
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
    use std::fs::File;
    use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::FileExt;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use kvm_bindings::kvm_pre_fault_memory;

    use super::*;
    use crate::memory::{create_huge, shmem_thp_is_allowed};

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

    /// A saved CPUID that this host has made itself is never refused, whatever the kernel.
    #[test]
    fn every_new_vcpu_could_be_restored() {
        let host = Host::open().unwrap();
        for vcpus in [1, 3, 64] {
            let topology = Topology::one_package(vcpus);
            let offer = Offer::new(&host, &topology).unwrap();
            let map = AddressMap::direct_boot(1 << 30, host.guest_address_bits().unwrap()).unwrap();
            for id in (0..vcpus).map(|index| topology.apic_id(index)) {
                let cpuid = offer.cpuid(id, &topology, &map).unwrap();
                let result = cpuid::check_saved(&cpuid, &cpuid);
                assert_eq!(result, Ok(()), "vCPU {id} of {vcpus}");
            }
        }
    }

    /// Whether this process has another descriptor of the same open file. The numbers of
    /// other files do not matter, although other threads can open and close them now.
    fn is_open_elsewhere(file: &OwnedFd) -> bool {
        const KCMP_FILE: libc::c_int = 0;
        let own = file.as_raw_fd();
        let is_same = |other: i32| {
            let pid = std::process::id();
            // SAFETY: the call has no memory operand.
            let result = unsafe { libc::syscall(libc::SYS_kcmp, pid, pid, KCMP_FILE, own, other) };
            let error = std::io::Error::last_os_error();
            // The other one can be closed by now.
            let is_known = result >= 0 || error.raw_os_error() == Some(libc::EBADF);
            assert!(is_known, "{error}");
            result == 0
        };
        let entries = std::fs::read_dir("/proc/self/fd").unwrap();
        let numbers = entries.map(|e| e.unwrap().file_name().into_string().unwrap());
        let mut numbers = numbers.map(|n| n.parse().unwrap());
        numbers.any(|n: i32| n != own && is_same(n))
    }

    /// The machine starts the next VM only if both parts are gone.
    #[test]
    fn a_vm_is_gone_only_after_it_is_closed_and_its_ram_unmapped() {
        const TIMEOUT: Duration = Duration::from_secs(60);
        let host = Host::open().unwrap();
        let map = AddressMap::direct_boot(4 << 20, host.guest_address_bits().unwrap()).unwrap();
        let vm = VmBuilder::new(&host, &map, Topology::one_package(1))
            .unwrap()
            .build();
        let watch = Arc::new(vm.watch());
        let (sender, closed) = mpsc::channel();
        let seen = Arc::clone(&watch);
        let open = &vm.resources.open;
        // The VM itself stays open with this, but the test can recognize its descriptor.
        // SAFETY: the VM is open.
        let fd = unsafe { BorrowedFd::borrow_raw(open.fd.as_raw_fd()) };
        let duplicate = fd.try_clone_to_owned().unwrap();
        assert!(is_open_elsewhere(&duplicate));
        open.after_close.set(move || {
            let is_closed = !is_open_elsewhere(&duplicate);
            sender.send((is_closed, seen.vm.is_gone())).unwrap();
        });
        let ram = vm.ram();
        assert!(!watch.is_gone());
        drop(vm);
        assert_eq!(closed.recv_timeout(TIMEOUT), Ok((true, false)));
        // Another thread can be the last user.
        let start = Instant::now();
        while !watch.vm.is_gone() {
            assert!(start.elapsed() < TIMEOUT);
            std::thread::yield_now();
        }
        assert!(!watch.is_gone());
        drop(ram);
        assert!(watch.is_gone());
    }

    /// Lets KVM map all RAM as if the guest had read it, and returns how many pages of
    /// 2 MiB it used for that.
    fn huge_pages_of_the_guest(vm: &Vm) -> u64 {
        // `_IOWR(KVMIO, 0xd5, struct kvm_pre_fault_memory)` and `_IO(KVMIO, 0xce)`
        const KVM_PRE_FAULT_MEMORY: libc::Ioctl = 0xc040_aed5_u32 as libc::Ioctl;
        const KVM_GET_STATS_FD: libc::Ioctl = 0xaece;
        let vcpu = vm.resources.open.fd.create_vcpu(0).unwrap();
        for range in vm.map.ram_ranges() {
            let mut argument = kvm_pre_fault_memory {
                gpa: range.start(),
                size: range.len(),
                ..Default::default()
            };
            // The kernel stops early for signals, and stores what is left.
            while argument.size > 0 {
                // SAFETY: the kernel only accesses the argument, whose size is right.
                let result =
                    unsafe { libc::ioctl(vcpu.as_raw_fd(), KVM_PRE_FAULT_MEMORY, &mut argument) };
                let error = std::io::Error::last_os_error();
                let retry = matches!(error.raw_os_error(), Some(libc::EINTR | libc::EAGAIN));
                assert!(result == 0 || retry, "{error}");
            }
        }
        // SAFETY: the call has no memory operand, and the new descriptor has no other owner.
        let stats = unsafe {
            let fd = libc::ioctl(vm.resources.open.fd.as_raw_fd(), KVM_GET_STATS_FD);
            assert!(fd >= 0, "{}", std::io::Error::last_os_error());
            File::from_raw_fd(fd)
        };
        let read = |offset: usize, len: usize| {
            let mut data = vec![0; len];
            stats.read_exact_at(&mut data, offset as u64).unwrap();
            data
        };
        let u32_at = |data: &[u8], at| u32::from_ne_bytes(data[at..at + 4].try_into().unwrap());
        // `struct kvm_stats_header`, then `struct kvm_stats_desc`, each with its name.
        let header = read(0, 24);
        let [name_size, count, descriptions, values] =
            [4, 8, 16, 20].map(|at| u32_at(&header, at) as usize);
        for i in 0..count {
            let description = read(descriptions + i * (16 + name_size), 16 + name_size);
            if description[16..].starts_with(b"pages_2m\0") {
                let value = read(values + u32_at(&description, 8) as usize, 8);
                return u64::from_ne_bytes(value.try_into().unwrap());
            }
        }
        panic!("KVM does not count its pages");
    }

    #[test]
    fn kvm_uses_the_2_mib_pages() {
        let host = Host::open().unwrap();
        let bits = host.guest_address_bits().unwrap();
        // The last 4 KiB cannot be in such a page.
        let map = AddressMap::direct_boot((4 << 20) + 0x1000, bits).unwrap();
        let create = |allocation| {
            let topology = Topology::one_package(1);
            let vm = VmBuilder::with_ram(&host, &map, topology, allocation, &|| false);
            let vm = vm.unwrap().build();
            let status = vm.ram_status().clone();
            assert_eq!(status.allocation, allocation);
            (vm, status)
        };
        let Some((vm, _)) = create_huge(|| create(RamAllocation::Prepared)) else {
            return;
        };
        assert_eq!(huge_pages_of_the_guest(&vm), 2);
        // Nothing else combines pages.
        let (vm, _) = create(RamAllocation::OnDemand);
        let huge = huge_pages_of_the_guest(&vm);
        if shmem_thp_is_allowed() {
            assert!(huge <= 2);
        } else {
            assert_eq!(huge, 0);
        }
    }

    #[test]
    fn a_canceled_vm_is_not_created() {
        let host = Host::open().unwrap();
        let map = AddressMap::direct_boot(4 << 20, host.guest_address_bits().unwrap()).unwrap();
        let topology = Topology::one_package(1);
        let result = VmBuilder::with_ram(&host, &map, topology, RamAllocation::Prepared, &|| true);
        assert!(matches!(result, Err(VmError::Canceled)));
    }
}
