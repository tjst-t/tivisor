//! The clocks that all vCPUs of a VM share (S-T1).

use kvm_bindings::{KVM_CLOCK_TSC_STABLE, kvm_clock_data};
use kvm_ioctls::VmFd;

use crate::vcpu::Vcpu;
use crate::vm::{VmError, kvm_error};

/// Whether all vCPUs of a VM have the same time.
///
/// Without that, the guest works, but its time can go back when a thread moves to another
/// vCPU, and Windows gets much slower.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockStatus {
    /// The TSCs of all vCPUs have the same offset. The guest can change this with
    /// IA32_TSC_ADJUST, which `kvm_has_one_clock` does not show.
    pub same_tsc_offset: bool,
    /// KVM calculates kvmclock for all vCPUs from one moment. This needs a host whose
    /// clocksource is the TSC, and the guest can also prevent it.
    ///
    /// KVM decides this when it sets kvmclock and when a vCPU runs. A changed offset shows
    /// only after that.
    pub kvm_has_one_clock: bool,
}

impl ClockStatus {
    /// `offsets` are those of all vCPUs.
    pub(crate) fn read(vm: &VmFd, offsets: &[u64]) -> Result<Self, VmError> {
        let clock = vm.get_clock().map_err(kvm_error("read kvmclock"))?;
        Ok(Self {
            same_tsc_offset: offsets.iter().all(|o| *o == offsets[0]),
            kvm_has_one_clock: clock.flags & KVM_CLOCK_TSC_STABLE != 0,
        })
    }

    /// Whether the vCPUs share one clock.
    pub fn is_common(self) -> bool {
        self.same_tsc_offset && self.kvm_has_one_clock
    }
}

/// Gives all vCPUs the TSC offset of the first one, before any of them has run.
///
/// KVM also does this when it creates vCPUs, but under conditions of its own.
pub(crate) fn unify(vm: &VmFd, vcpus: &[Vcpu]) -> Result<(), VmError> {
    let Some(first) = vcpus.first() else {
        return Ok(());
    };
    let offset = first.tsc_offset()?;
    // Also the first one, because KVM counts only the vCPUs that were written.
    for vcpu in vcpus {
        vcpu.set_tsc_offset(offset)?;
    }
    // KVM looks at the offsets now. Otherwise the status is known only after a run.
    let clock = vm.get_clock().map_err(kvm_error("read kvmclock"))?.clock;
    set_kvmclock(vm, clock)
}

/// Without the real time, so that KVM does not advance the clock by itself (S-L2).
fn set_kvmclock(vm: &VmFd, clock: u64) -> Result<(), VmError> {
    let clock = kvm_clock_data {
        clock,
        ..Default::default()
    };
    vm.set_clock(&clock).map_err(kvm_error("set kvmclock"))
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::address_map::AddressMap;
    use crate::host::Host;
    use crate::topology::Topology;
    use crate::vm::{Vm, VmBuilder};

    fn vm(vcpus: u32) -> Vm {
        let host = Host::open().unwrap();
        let map = AddressMap::direct_boot(4 << 20, host.guest_address_bits().unwrap()).unwrap();
        let vm = VmBuilder::new(&host, &map, Topology::one_package(vcpus));
        vm.unwrap().build()
    }

    fn status(vm: &Vm, vcpus: &[Vcpu]) -> ClockStatus {
        let offsets: Vec<u64> = vcpus.iter().map(|v| v.tsc_offset().unwrap()).collect();
        vm.clock_status(&offsets).unwrap()
    }

    const COMMON: ClockStatus = ClockStatus {
        same_tsc_offset: true,
        kvm_has_one_clock: true,
    };

    fn assert_common(status: ClockStatus) {
        assert_eq!(status, COMMON, "is the clocksource of this host the TSC?");
    }

    #[test]
    fn many_vcpus_share_one_clock() {
        let vm = vm(255);
        let vcpus = vm.create_vcpus().unwrap();
        assert_eq!(vcpus.len(), 255);
        assert_common(status(&vm, &vcpus));
        assert!(COMMON.is_common());
    }

    #[test]
    fn the_time_between_the_creation_of_two_vcpus_does_not_matter() {
        let vm = vm(3);
        let vcpus = vm.create_vcpus_with(|_| thread::sleep(Duration::from_secs(2)));
        let vcpus = vcpus.unwrap();
        assert_common(status(&vm, &vcpus));
    }

    #[test]
    fn a_different_offset_shows_in_the_status() {
        let vm = vm(4);
        let vcpus = vm.create_vcpus().unwrap();
        let offset = vcpus[0].tsc_offset().unwrap();
        for changed in [0, 2, 3] {
            vcpus[changed].set_tsc_offset(offset + 1).unwrap();
            let now = status(&vm, &vcpus);
            assert!(!now.same_tsc_offset && !now.is_common(), "{now:?}");
            // KVM notices it now.
            set_kvmclock(vm.keep_alive().fd(), 0).unwrap();
            assert!(!status(&vm, &vcpus).kvm_has_one_clock);

            unify(vm.keep_alive().fd(), &vcpus).unwrap();
            assert_common(status(&vm, &vcpus));
            for vcpu in &vcpus[1..] {
                let offset = vcpus[0].tsc_offset().unwrap();
                assert_eq!(vcpu.tsc_offset().unwrap(), offset);
            }
            vcpus[0].set_tsc_offset(offset).unwrap();
            unify(vm.keep_alive().fd(), &vcpus).unwrap();
        }
    }

    /// Four vCPUs, of which the last one has another clock.
    #[test]
    fn the_status_needs_the_offsets_of_all_vcpus() {
        let vm = vm(4);
        let vcpus = vm.create_vcpus().unwrap();
        let offset = vcpus[0].tsc_offset().unwrap();
        vcpus[3].set_tsc_offset(offset + 1).unwrap();
        for given in [0, 1, 3, 5, 9] {
            let error = vm.clock_status(&vec![offset; given]).unwrap_err();
            let expected = format!("there are {given} values for the 4 vCPUs of the VM");
            assert_eq!(error.to_string(), expected);
        }
        assert!(!status(&vm, &vcpus).same_tsc_offset);
    }

    #[test]
    fn kvmclock_goes_on_while_the_offsets_are_unified() {
        let vm = vm(2);
        let vcpus = vm.create_vcpus().unwrap();
        let fd = vm.keep_alive();
        let clock = || fd.fd().get_clock().unwrap().clock;
        // Now it is far from 0.
        thread::sleep(Duration::from_millis(50));
        for _ in 0..100 {
            let start = Instant::now();
            let before = clock();
            unify(fd.fd(), &vcpus).unwrap();
            let after = clock();
            let time = start.elapsed().as_nanos() as u64;
            assert!(after >= before, "{after} after {before}");
            // The two clocks of the host can differ by 0.05%.
            let limit = time + time / 1000 + 100;
            assert!(after - before <= limit, "{} in {time} ns", after - before);
        }
    }

    /// Without this, the other tests would pass because of what KVM does.
    #[test]
    fn the_creation_repairs_different_offsets() {
        let vm = vm(3);
        let vcpus = vm.create_vcpus_with(|vcpu| {
            let offset = 1_000_000 * u64::from(vcpu.id());
            vcpu.set_tsc_offset(offset).unwrap();
        });
        assert_common(status(&vm, &vcpus.unwrap()));
    }

    #[test]
    fn each_part_of_the_status_counts() {
        for (same_tsc_offset, kvm_has_one_clock) in [(true, false), (false, true), (false, false)] {
            let status = ClockStatus {
                same_tsc_offset,
                kvm_has_one_clock,
            };
            assert!(!status.is_common());
        }
    }
}
