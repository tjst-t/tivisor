//! How the vCPUs of a VM form packages, cores and threads (S-V1, S-I6).

use std::fmt;

use crate::saved::format::record;

/// The largest APIC ID (S-I6). 255 addresses all vCPUs, and larger IDs do not fit into
/// the messages of devices without an extension that is not implemented yet.
const MAX_APIC_ID: u32 = 254;

/// The packages, cores and threads that the guest sees.
///
/// An APIC ID consists of the numbers of the package, the core and the thread. Each has
/// as many bits as it needs, so there can be gaps between the IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Topology {
    packages: u32,
    cores_per_package: u32,
    threads_per_core: u32,
}

record!(Topology {
    packages: u32,
    cores_per_package: u32,
    threads_per_core: u32,
} check |topology: &Topology| {
    // The limits of the host are only known when the VM is created.
    topology.check(u32::MAX, u32::MAX).map_err(|_| "the topology of the vCPUs")
});

impl Topology {
    /// One package with `cores` cores of one thread. Each core is a vCPU.
    ///
    /// [`VmBuilder::new`](crate::vm::VmBuilder::new) checks whether the number is
    /// possible.
    pub const fn one_package(cores: u32) -> Self {
        Self {
            packages: 1,
            cores_per_package: cores,
            threads_per_core: 1,
        }
    }

    /// Checks the limits of TiVisor and those of KVM on this host: the number of vCPUs
    /// in a VM, and the number of vCPU IDs. The other methods need a topology that has
    /// passed.
    pub(crate) fn check(&self, host_vcpus: u32, host_ids: u32) -> Result<(), TopologyError> {
        let parts = [self.packages, self.cores_per_package, self.threads_per_core];
        if parts.contains(&0) {
            return Err(TopologyError::Empty);
        }
        // Counted first, because the rest could overflow for huge numbers.
        let all = parts.iter().copied().try_fold(1, u32::checked_mul);
        let vcpus = all.unwrap_or(u32::MAX);
        if vcpus > MAX_APIC_ID + 1 {
            return Err(TopologyError::TooMany { vcpus });
        }
        let highest = self.apic_id(vcpus - 1);
        if highest > MAX_APIC_ID {
            return Err(TopologyError::ApicId { highest });
        }
        if vcpus > host_vcpus || highest >= host_ids {
            return Err(TopologyError::Host {
                vcpus,
                highest,
                host_vcpus,
                host_ids,
            });
        }
        Ok(())
    }

    /// Number of vCPUs.
    pub(crate) fn vcpus(&self) -> u32 {
        self.packages * self.threads_per_package()
    }

    pub(crate) fn packages(&self) -> u32 {
        self.packages
    }

    pub(crate) fn threads_per_core(&self) -> u32 {
        self.threads_per_core
    }

    pub(crate) fn threads_per_package(&self) -> u32 {
        self.cores_per_package * self.threads_per_core
    }

    /// Bits of an APIC ID that select a thread of a core.
    pub(crate) fn thread_bits(&self) -> u32 {
        bits_for(self.threads_per_core)
    }

    /// Bits of an APIC ID that select a core of a package.
    pub(crate) fn core_bits(&self) -> u32 {
        bits_for(self.cores_per_package)
    }

    /// Bits of an APIC ID that select a thread of a package.
    pub(crate) fn package_shift(&self) -> u32 {
        self.thread_bits() + self.core_bits()
    }

    /// The APIC ID of a vCPU, which is also its ID in KVM. `index` counts all vCPUs.
    pub(crate) fn apic_id(&self, index: u32) -> u32 {
        let thread = index % self.threads_per_core;
        let core = index / self.threads_per_core % self.cores_per_package;
        let package = index / self.threads_per_package();
        package << self.package_shift() | core << self.thread_bits() | thread
    }
}

fn bits_for(count: u32) -> u32 {
    count.next_power_of_two().ilog2()
}

/// Why a VM cannot have a topology.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopologyError {
    /// There is no vCPU.
    Empty,
    /// TiVisor does not support so many vCPUs.
    TooMany {
        /// The number of vCPUs.
        vcpus: u32,
    },
    /// The highest APIC ID is too large, because the IDs have gaps.
    ApicId {
        /// That ID.
        highest: u32,
    },
    /// KVM on this host does not support so many vCPUs or such high IDs.
    Host {
        /// The number of vCPUs.
        vcpus: u32,
        /// The highest APIC ID.
        highest: u32,
        /// How many vCPUs a VM can have on this host.
        host_vcpus: u32,
        /// How many IDs KVM has on this host, beginning at 0.
        host_ids: u32,
    },
}

impl fmt::Display for TopologyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "a VM needs at least one vCPU"),
            Self::TooMany { vcpus } => write!(
                f,
                "a VM cannot have {vcpus} vCPUs; the limit is {}",
                MAX_APIC_ID + 1
            ),
            Self::ApicId { highest } => write!(
                f,
                "the CPU topology needs the APIC ID {highest}; the limit is {MAX_APIC_ID}"
            ),
            Self::Host {
                vcpus,
                highest,
                host_vcpus,
                host_ids,
            } => write!(
                f,
                "KVM on this host cannot run {vcpus} vCPUs with IDs up to {highest}; the \
                 limits are {host_vcpus} vCPUs and {host_ids} IDs"
            ),
        }
    }
}

impl std::error::Error for TopologyError {}

#[cfg(test)]
impl Topology {
    /// Any topology, to test what depends on one.
    pub(crate) fn new(packages: u32, cores_per_package: u32, threads_per_core: u32) -> Self {
        Self {
            packages,
            cores_per_package,
            threads_per_core,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_of_one_package_have_no_gaps() {
        for cores in [1, 2, 3, 5, 6, 8, 255] {
            let topology = Topology::one_package(cores);
            assert_eq!(topology.check(1024, 4096), Ok(()));
            assert_eq!(topology.vcpus(), cores);
            assert!((0..cores).all(|i| topology.apic_id(i) == i));
        }
    }

    #[test]
    fn each_part_of_an_id_has_its_own_bits() {
        let topology = Topology::new(2, 3, 2);
        let ids: Vec<_> = (0..topology.vcpus()).map(|i| topology.apic_id(i)).collect();
        assert_eq!(ids, [0, 1, 2, 3, 4, 5, 8, 9, 10, 11, 12, 13]);
    }

    #[test]
    fn impossible_topologies_are_rejected() {
        let check = |topology: Topology| topology.check(1024, 4096);
        for (packages, cores, threads) in [(0, 1, 1), (1, 0, 1), (1, 1, 0)] {
            let topology = Topology::new(packages, cores, threads);
            assert_eq!(check(topology), Err(TopologyError::Empty));
        }
        for (cores, vcpus) in [(256, 256), (u32::MAX, u32::MAX)] {
            let topology = Topology::one_package(cores);
            assert_eq!(check(topology), Err(TopologyError::TooMany { vcpus }));
        }
        let overflow = Topology::new(1 << 16, 1 << 16, 1);
        let vcpus = u32::MAX;
        assert_eq!(check(overflow), Err(TopologyError::TooMany { vcpus }));
        // Few vCPUs, but large gaps.
        let gaps = Topology::new(3, 65, 1);
        assert_eq!(
            check(gaps),
            Err(TopologyError::ApicId {
                highest: 2 << 7 | 64
            })
        );
    }

    #[test]
    fn the_limits_of_the_host_count_too() {
        let topology = Topology::new(2, 3, 1); // IDs 0 to 6
        assert_eq!(topology.check(6, 7), Ok(()));
        for (vcpus, ids) in [(5, 7), (6, 6)] {
            let error = topology.check(vcpus, ids).unwrap_err();
            assert!(matches!(error, TopologyError::Host { highest: 6, .. }));
        }
    }
}
