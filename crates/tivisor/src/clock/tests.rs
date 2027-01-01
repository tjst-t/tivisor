use std::cell::Cell;
use std::thread::{self, LocalKey};
use std::time::Duration;

use super::*;
use crate::address_map::AddressMap;
use crate::host::Host;
use crate::range_map::AddressRange;
use crate::topology::Topology;
use crate::vm::{Vm, VmBuilder};

/// A guest that does not use kvmclock.
const NO_PAGES: GuestPages = GuestPages(Vec::new());

fn vm(vcpus: u32) -> Vm {
    let host = Host::open().unwrap();
    let map = AddressMap::direct_boot(4 << 20, host.guest_address_bits().unwrap()).unwrap();
    let vm = VmBuilder::new(&host, &map, Topology::one_package(vcpus));
    vm.unwrap().build()
}

fn status(vm: &Vm, vcpus: &[Vcpu]) -> ClockStatus {
    vm.clock_status(&vcpu_clocks(vcpus)).unwrap()
}

fn vcpu_clocks<'a>(vcpus: impl IntoIterator<Item = &'a Vcpu>) -> Vec<VcpuClock> {
    vcpus.into_iter().map(|v| v.clock().unwrap()).collect()
}

/// The host can be too busy to read the clocks at one moment, but not every time. This is for
/// the tests that are about something else.
pub(crate) fn read_clocks(vm: &Vm, vcpus: &[VcpuClock]) -> (ClockState, ClockMoment) {
    retry(|| vm.clocks(vcpus.to_vec())).unwrap()
}

/// The same for the only vCPU of a VM.
pub(crate) fn read_clocks_of(vcpu: &Vcpu) -> ClockState {
    let clocks = retry(|| read(vcpu.vm(), vec![vcpu.clock().unwrap()]));
    clocks.unwrap().0
}

fn clocks<'a>(vm: &Vm, vcpus: impl IntoIterator<Item = &'a Vcpu>) -> ClockState {
    read_clocks(vm, &vcpu_clocks(vcpus)).0
}

type Busy = LocalKey<Cell<usize>>;

thread_local! {
    /// How many of the next readings of the clocks of the host fail in this thread.
    pub(super) static BUSY_READINGS: Cell<usize> = const { Cell::new(0) };
    /// The same for the checks of a TSC.
    pub(super) static BUSY_CHECKS: Cell<usize> = const { Cell::new(0) };
    /// The error of the readings in this thread, instead of the real one, which is hardly ever the same
    /// twice.
    pub(crate) static ERROR_OF_READINGS: Cell<Option<u64>> = const { Cell::new(None) };
    /// By how much the real time of the host is later when this thread decides how much a guest has
    /// missed ([`ClockState::advance`]).
    pub(crate) static LATER: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

/// The next `count` readings of this thread fail.
pub(crate) fn fail_readings(count: usize) {
    BUSY_READINGS.set(count);
}

pub(super) fn be_too_busy(busy: &'static Busy) -> Result<(), ClockError> {
    let left = busy.get();
    busy.set(left.saturating_sub(1));
    check_error(if left > 0 { MAX_ERROR + 1 } else { 0 })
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
        let clocks = vec![vcpus[0].clock().unwrap(); given];
        let error = vm.clock_status(&clocks).unwrap_err();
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
        let start = host_clock(libc::CLOCK_MONOTONIC_RAW);
        let before = clock();
        unify(fd.fd(), &vcpus).unwrap();
        let after = clock();
        let time = host_clock(libc::CLOCK_MONOTONIC_RAW) - start;
        assert!(after >= before, "{after} after {before}");
        // Neither clock is corrected by NTP. KVM rounds the frequency to 1 kHz.
        let limit = time + time / 1_000_000 + 10;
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

#[test]
fn a_guest_gets_its_frequency_or_an_error() {
    const HOST: u32 = 2_000_000;
    // 250 ppm of the host are 500 kHz.
    let near = [HOST - 500, HOST - 1, HOST, HOST + 1, HOST + 500];
    let far = [1, HOST / 2, HOST - 501, HOST + 501, HOST * 2, u32::MAX];
    for can_scale in [false, true] {
        for guest in near {
            let result = needs_scaling(HOST, guest, 250, can_scale);
            assert!(matches!(result, Ok(false)), "{guest}: {result:?}");
        }
        for guest in far {
            match needs_scaling(HOST, guest, 250, can_scale) {
                Ok(true) => assert!(can_scale),
                Err(ClockError::NoScaling { host, guest: g }) => {
                    assert!(!can_scale);
                    assert_eq!((host, g), (HOST, guest));
                }
                other => panic!("{guest}: {other:?}"),
            }
        }
        // KVM does nothing within its tolerance, and that would be wrong by too much.
        for guest in [HOST - 501, HOST + 501, HOST + 2000] {
            let result = needs_scaling(HOST, guest, 1000, can_scale);
            assert!(matches!(result, Err(ClockError::Ignored { .. })));
        }
        // With a smaller tolerance, KVM needs the CPU for a small difference, too.
        let result = needs_scaling(HOST, HOST + 1, 0, can_scale);
        assert_eq!(result.ok(), can_scale.then_some(true));
        assert!(needs_scaling(HOST, 0, u32::MAX, can_scale).is_err());
    }
}

/// Measured with KVM, step by step (chapter 6 of the design).
#[test]
fn the_limits_of_the_tolerance_are_those_of_kvm() {
    const HOST: u32 = 3_092_673;
    for (difference, within) in [(-775, false), (-774, true), (773, true), (774, false)] {
        let guest = HOST.wrapping_add_signed(difference);
        assert_eq!(is_within(HOST, guest, 250), within, "{difference}");
    }
}

#[test]
fn a_frequency_converts_between_cycles_and_time() {
    let host = TscFrequency {
        host_khz: 3_000_000,
        guest_khz: 3_000_000,
        ratio: None,
    };
    assert_eq!(host.scale(u64::MAX), u64::MAX);
    assert_eq!(cycles(1_000, 3_000_000), 3_000);
    assert_eq!(host.nanoseconds(5, 3_005), 1_000);
    assert_eq!(host.nanoseconds(3_005, 5), -1_000);
    assert_eq!(host.error_ppm(), 0.0);
    // The host counts for the time between two of its values, the guest for its cycles.
    let half = TscFrequency {
        guest_khz: 1_500_000,
        ratio: Some((1 << 31, 32)),
        ..host
    };
    assert_eq!(half.scale(u64::MAX), u64::MAX / 2);
    assert_eq!(cycles(u64::MAX, 1_000_000), u64::MAX.into());
    // 30 days with 5 GHz, whose product has more than 64 bits.
    assert_eq!(
        cycles(2_592_000_000_000_000, 5_000_000),
        12_960_000_000_000_000
    );
    // The TSC itself wraps around.
    assert_eq!(cycles(1 << 62, 5_000_000), 5 << 62);
    assert_eq!(half.nanoseconds(5, 3_005), 1_000);
    assert!(half.is_exact());
    assert_eq!(half.error_ppm(), 0.0);
    let ignored = TscFrequency {
        guest_khz: 3_000_300,
        ..host
    };
    assert!(!ignored.is_exact());
    assert!((ignored.error_ppm() + 100.0).abs() < 0.1);
}

#[test]
fn the_most_exact_of_several_readings_is_used() {
    let count = Cell::new(0);
    let read = || {
        let n = count.replace(count.get() + 1);
        if n != 7 {
            thread::sleep(Duration::from_millis(2));
        }
        Ok(n)
    };
    let before = host_tsc();
    let (tsc, n, cycles) = bracket(read).unwrap();
    assert!((before..host_tsc()).contains(&tsc));
    assert_eq!(count.get(), ATTEMPTS);
    // On a busy host, another one may have been faster.
    assert!(n == 7 || cycles > 1_000_000, "{n} with {cycles}");
}

#[test]
fn each_error_says_what_is_wrong() {
    let error = || kvm_error("read kvmclock")(kvm_ioctls::Error::new(libc::EIO));
    let errors = [
        (ClockError::Vm(error()), "read kvmclock"),
        (ClockError::Imprecise { nanoseconds: 12345 }, "12345 ns"),
        (ClockError::TooLarge("kvmclock"), "kvmclock is too large"),
        (
            ClockError::TooLong {
                passed: Duration::from_nanos(400_001_234_567),
                stopped: Duration::from_secs(200),
                max: Duration::from_secs(600),
            },
            "400.001 s have passed since the VM was saved, and it had already been stopped for \
             200.000 s then, but its guest may only miss 600 s in total",
        ),
        (
            ClockError::WrongFrequency { vm: 10, saved: 20 },
            "VM has 10 kHz, but the saved one had 20 kHz",
        ),
        (
            ClockError::Impossible {
                host: 10,
                guest: 20,
            },
            "host with 10 kHz cannot have saved a TSC with 20 kHz",
        ),
        (
            ClockError::NoScaling {
                host: 10,
                guest: 20,
            },
            "with 20 kHz, but this host has 10 kHz",
        ),
        (
            ClockError::Ignored {
                host: 10,
                guest: 20,
                tolerance: 30,
            },
            "up to 30 ppm (tsc_tolerance_ppm)",
        ),
        (
            ClockError::WrongTsc {
                vcpu: 3,
                cycles: -7,
            },
            "TSC of vCPU 3 is wrong after it was set: it is -7 cycles",
        ),
        (
            ClockError::ReadTolerance(io::Error::other("no")),
            "tsc_tolerance_ppm: no",
        ),
        (ClockError::UnknownFrequency, "not stable"),
    ];
    for (error, part) in errors {
        let text = error.to_string();
        assert!(text.contains(part), "{text}");
    }
}

#[test]
fn a_pair_that_is_not_exact_enough_is_an_error() {
    check_error(MAX_ERROR).unwrap();
    let result = check_error(MAX_ERROR + 1);
    assert!(matches!(
        result,
        Err(ClockError::Imprecise {
            nanoseconds: 10_001
        })
    ));
}

#[test]
fn a_vm_on_a_host_without_a_stable_tsc_works_but_has_no_clocks() {
    let vm = vm(2);
    let vcpus = vm.create_vcpus().unwrap();
    let first = clocks(&vm, &vcpus);
    vm.pretend_tsc_frequency(None);
    assert_common(status(&vm, &vcpus));
    assert_eq!(vm.tsc_frequency(), None);
    let result = vm.clocks(vcpu_clocks(&vcpus));
    assert!(matches!(result, Err(ClockError::UnknownFrequency)));
    let vcpus: Vec<&Vcpu> = vcpus.iter().collect();
    let result = set(&vm.keep_alive(), &vcpus, &first, &NO_PAGES, Duration::ZERO);
    assert!(matches!(result, Err(ClockError::UnknownFrequency)));
}

/// The TSC of the guest was as fast as the one of the old host, although the guest expected
/// something else.
#[test]
fn the_tsc_is_advanced_as_fast_as_it_was() {
    const HOUR: Duration = Duration::from_secs(3600);
    let vm = vm(1);
    let vcpus = vm.create_vcpus().unwrap();
    let offsets = [vcpus[0].tsc_offset().unwrap()];
    let saved = clocks(&vm, &vcpus);
    assert_eq!(saved.host_khz, saved.tsc_khz);
    assert!(!saved.tsc_was_scaled);
    assert_eq!(saved.tsc_offsets, offsets);
    // 200 ppm less. In an hour, this is 720 ms.
    let other = saved.tsc_khz - saved.tsc_khz / 5_000;
    for (host_khz, tsc_was_scaled, real) in [
        (saved.tsc_khz, false, saved.tsc_khz),
        (other, false, other),
        (other, true, saved.tsc_khz),
    ] {
        let state = ClockState {
            host_khz,
            tsc_was_scaled,
            ..saved.clone()
        };
        set(&vm.keep_alive(), &[&vcpus[0]], &state, &NO_PAGES, HOUR).unwrap();
        let now = clocks(&vm, &vcpus);
        // The clock went on after it was set, which does not count.
        let advance = HOUR.as_nanos() as u64;
        let after = now.pm_timer - saved.pm_timer - advance;
        let cycles = |nanoseconds, khz| cycles(nanoseconds, khz) as u64;
        let advanced = now.tsc[0] - saved.tsc[0] - cycles(after, saved.tsc_khz);
        let wrong = advanced.abs_diff(cycles(advance, real));
        let limit = cycles(after + 10_000, saved.tsc_khz);
        assert!(wrong <= limit, "{wrong} of {advanced} cycles");
    }
    // Only scaling could do this.
    let state = ClockState {
        host_khz: saved.tsc_khz / 2,
        ..saved
    };
    let result = set(
        &vm.keep_alive(),
        &[&vcpus[0]],
        &state,
        &NO_PAGES,
        Duration::ZERO,
    );
    assert!(matches!(result, Err(ClockError::Impossible { .. })));
}

#[test]
fn a_moment_belongs_to_one_vm() {
    let [one, other] = [vm(2), vm(2)];
    let [vcpus, others] = [&one, &other].map(|vm| vm.create_vcpus().unwrap());
    let clocks = vcpu_clocks(&vcpus);
    thread::sleep(Duration::from_millis(20));
    let before = Instant::now();
    let moment = read_clocks(&one, &clocks).1;
    for (vcpu, clock) in vcpus.iter().zip(&clocks) {
        let (known, until) = moment.of(vcpu.vm().id(), vcpu.id()).unwrap();
        assert_eq!(known.vcpu, vcpu.id());
        // The shortest time that is possible.
        let time = moment.time[0] - clock.read[1];
        assert_eq!(until, time);
        assert!(time >= Duration::from_millis(20) && moment.time[0] >= before);
        assert!(vcpu.state_since(&moment).is_ok());
    }
    let state = others[0].state_since(&moment);
    assert_eq!(state, Err(crate::vcpu_state::StateError::OtherClocks));

    let refused = |clocks: Vec<VcpuClock>| {
        let status = one.clock_status(&clocks);
        assert!(matches!(status, Err(VmError::OtherVcpus)), "{status:?}");
        let result = one.clocks(clocks);
        assert!(matches!(result, Err(ClockError::Vm(VmError::OtherVcpus))));
    };
    refused(vcpu_clocks(&others));
    refused(vec![clocks[0].clone(), others[1].clock().unwrap()]);
    refused(vec![clocks[1].clone(), clocks[0].clone()]);
    refused(vec![clocks[0].clone(), clocks[0].clone()]);
}

#[test]
fn only_an_imprecise_reading_is_repeated_and_not_forever() {
    let imprecise = |nanoseconds| ClockError::Imprecise { nanoseconds };
    let count = Cell::new(0);
    let next = || {
        count.set(count.get() + 1);
        count.get()
    };
    let result = retry(|| match next() {
        1..=5 => Err(imprecise(20_000)),
        n => Ok(n),
    });
    assert_eq!(result.unwrap(), 6);
    count.set(0);
    let result: Result<(), _> = retry(|| Err(imprecise(next())));
    assert!(matches!(
        result,
        Err(ClockError::Imprecise { nanoseconds: 100 })
    ));
    count.set(0);
    let result: Result<(), _> = retry(|| {
        next();
        Err(ClockError::UnknownFrequency)
    });
    assert!(matches!(result, Err(ClockError::UnknownFrequency)));
    assert_eq!(count.get(), 1);
}

/// The VM would have to be created again otherwise.
#[test]
fn a_restore_waits_until_the_host_is_less_busy() {
    let vm = vm(2);
    let vcpus = vm.create_vcpus().unwrap();
    let saved = clocks(&vm, &vcpus);
    let vcpus: Vec<&Vcpu> = vcpus.iter().collect();
    let set = || set(&vm.keep_alive(), &vcpus, &saved, &NO_PAGES, Duration::ZERO);
    // The other half is for the real host, which can be too busy as well.
    const SOME: usize = RETRIES / 2;
    for busy in [&BUSY_READINGS, &BUSY_CHECKS] {
        busy.set(SOME);
        let (status, since, error) = set().unwrap();
        assert!(error <= MAX_ERROR);
        // Two readings of the TSC are never the same, so 0 means that nobody has measured it.
        assert!(error > 0);
        assert_common(status);
        assert_eq!(busy.get(), 0);
        // The clocks went on during all attempts, so the timers have to go on too.
        assert!(since.elapsed() >= Duration::from_millis(SOME as u64));
        // Exactly as many as there are attempts.
        busy.set(RETRIES);
        assert!(matches!(set(), Err(ClockError::Imprecise { .. })));
        assert_eq!(busy.get(), 0);
    }
    // The caller of a save can decide itself.
    BUSY_READINGS.set(1);
    let result = vm.clocks(vcpu_clocks(vcpus.iter().copied()));
    assert!(matches!(result, Err(ClockError::Imprecise { .. })));
    assert_eq!(BUSY_READINGS.get(), 0);
    clocks(&vm, vcpus.iter().copied());
}

#[test]
fn an_unstable_tsc_is_no_error() {
    let frequency = |khz, errno| TscFrequency::from_kvm(khz, kvm_ioctls::Error::new(errno));
    assert_eq!(frequency(0, 0).unwrap(), None);
    assert_eq!(frequency(-1, libc::EIO).unwrap(), None);
    assert!(frequency(-1, libc::EINVAL).is_err());
    let found = frequency(3_000_000, 0).unwrap().unwrap();
    assert_eq!(
        (found.host_khz(), found.guest_khz()),
        (3_000_000, 3_000_000)
    );
}

#[test]
fn a_wrong_offset_is_found() {
    let vm = vm(2);
    let vcpus = vm.create_vcpus().unwrap();
    let frequency = vm.tsc_frequency().unwrap();
    let millisecond = u64::from(frequency.host_khz());
    let right = vcpus[1].tsc_offset().unwrap();
    let check = || retry(|| check_tsc(&vcpus[1], &frequency, right));
    check().unwrap();
    for wrong in [millisecond, millisecond.wrapping_neg()] {
        vcpus[1].set_tsc_offset(right.wrapping_add(wrong)).unwrap();
        // KVM accepted the offset, but it is not the expected one.
        let result = check();
        let Err(ClockError::WrongTsc { vcpu: 1, cycles }) = result else {
            panic!("{result:?}");
        };
        assert_eq!(cycles.is_negative(), wrong.cast_signed().is_negative());
    }
}

/// The offset is calculated with a frequency that the guest does not have.
#[test]
fn clocks_are_not_set_if_kvm_scales_the_tsc_differently() {
    let host = Host::open().unwrap();
    let map = AddressMap::direct_boot(4 << 20, host.guest_address_bits().unwrap()).unwrap();
    let khz = vm(1).tsc_frequency().unwrap().host_khz();
    let half = khz / 2;
    for (asked, ratio) in [
        // KVM does not scale it.
        (khz, Some((1 << 47, 48))),
        // KVM scales it.
        (half, None),
    ] {
        let mut builder = VmBuilder::new(&host, &map, Topology::one_package(2)).unwrap();
        match builder.set_tsc_khz(asked) {
            Ok(_) => {}
            Err(ClockError::NoScaling { .. }) => {
                println!("skipped {asked} kHz: this host cannot scale the TSC");
                continue;
            }
            Err(e) => panic!("{e}"),
        }
        let vm = builder.build();
        let vcpus = vm.create_vcpus().unwrap();
        let vcpus: Vec<&Vcpu> = vcpus.iter().collect();
        let mut saved = clocks(&vm, vcpus.iter().copied());
        let set =
            |saved: &ClockState| set(&vm.keep_alive(), &vcpus, saved, &NO_PAGES, Duration::ZERO);
        assert_common(set(&saved).unwrap().0);
        let right = vm.tsc_frequency().unwrap();
        vm.pretend_tsc_frequency(Some(TscFrequency { ratio, ..right }));
        saved.tsc_was_scaled = true;
        let result = set(&saved);
        assert!(
            matches!(result, Err(ClockError::WrongTsc { vcpu: 0, .. })),
            "{result:?}"
        );
    }
}

/// The guest can take away the pair of KVM, but how exact the replacement is depends only on
/// the host.
#[test]
fn many_vcpus_without_a_common_clock_do_not_prevent_a_save() {
    let vm = vm(255);
    let vcpus = vm.create_vcpus().unwrap();
    for vcpu in &vcpus {
        let offset = vcpu.tsc_offset().unwrap();
        vcpu.set_tsc_offset(offset + u64::from(vcpu.id())).unwrap();
    }
    // KVM notices it now.
    set_kvmclock(vm.keep_alive().fd(), 0).unwrap();
    let errors = (0..100).map(|_| {
        let clocks = clocks(&vm, &vcpus);
        assert!(!clocks.was_common);
        clocks.error
    });
    println!("up to {} ns", errors.max().unwrap());
}

#[test]
fn the_status_can_be_read_again_without_the_vcpus() {
    let vm = vm(1);
    let vcpus = vm.create_vcpus().unwrap();
    let now = status(&vm, &vcpus);
    for same_tsc_offset in [true, false] {
        // KVM has changed its mind since then.
        let old = ClockStatus {
            same_tsc_offset,
            kvm_has_one_clock: !now.kvm_has_one_clock,
        };
        let expected = ClockStatus {
            same_tsc_offset,
            ..now
        };
        assert_eq!(old.again(&vm.keep_alive()).unwrap(), expected);
    }
}

#[test]
fn the_time_since_the_save_is_only_added_if_someone_wants_it() {
    const NOW: u64 = 1_700_000_000_000_000_000;
    const HOUR: u64 = 3_600_000_000_000;
    const MONTH: u64 = 720 * HOUR;
    const LIMIT: u64 = HOUR / 6;
    let state = |real_time| ClockState {
        kvmclock: 1000,
        tsc: vec![5],
        tsc_khz: 3_000_000,
        host_khz: 3_000_000,
        tsc_was_scaled: false,
        pm_timer: 2000,
        real_time,
        stopped: 0,
        tsc_offsets: vec![0],
        was_common: true,
        error: 0,
    };
    let up_to = |max| GuestTime::Real {
        max: Duration::from_nanos(max),
    };
    let advance = |time, behind: Option<u64>| Advance {
        time: Duration::from_nanos(time),
        behind: behind.map(Duration::from_nanos),
    };
    assert_eq!(GuestTime::default(), GuestTime::Saved);
    assert_eq!(GuestTime::REAL, up_to(LIMIT));
    for (real_time, time, expected) in [
        // Whatever the clocks of the hosts show.
        (NOW - MONTH, GuestTime::Saved, advance(0, None)),
        (NOW + MONTH, GuestTime::Saved, advance(0, None)),
        (0, GuestTime::Saved, advance(0, None)),
        (NOW, GuestTime::REAL, advance(0, None)),
        (NOW - 1, GuestTime::REAL, advance(1, None)),
        (NOW - LIMIT, GuestTime::REAL, advance(LIMIT, None)),
        (NOW - LIMIT - 1, up_to(LIMIT + 1), advance(LIMIT + 1, None)),
        (NOW - MONTH, up_to(MONTH), advance(MONTH, None)),
        (NOW - MONTH, up_to(u64::MAX), advance(MONTH, None)),
        // The clock of this host is wrong, or the one of the save was.
        (NOW + 1, GuestTime::REAL, advance(0, Some(1))),
        (NOW + MONTH, up_to(0), advance(0, Some(MONTH))),
        (u64::MAX, GuestTime::REAL, advance(0, Some(u64::MAX - NOW))),
    ] {
        let result = state(real_time).advance_at(time, NOW).unwrap();
        assert_eq!(result, expected, "{real_time} {time:?}");
    }
    for (real_time, max) in [(NOW - LIMIT - 1, LIMIT), (NOW - 1, 0), (0, LIMIT)] {
        let result = state(real_time).advance_at(up_to(max), NOW);
        let Err(ClockError::TooLong {
            passed,
            stopped,
            max: limit,
        }) = result
        else {
            panic!("{result:?}");
        };
        assert_eq!(passed, Duration::from_nanos(NOW - real_time));
        assert_eq!(stopped, Duration::ZERO);
        assert_eq!(limit, Duration::from_nanos(max));
    }
    // What the guest has missed before the save counts too.
    for (stopped, missed, max) in [
        (LIMIT - 5, 5, LIMIT),
        (LIMIT, 0, LIMIT),
        (0, LIMIT, LIMIT),
        (MAX_TIME, NOW - 1, MAX_TIME + NOW - 1),
    ] {
        let state = ClockState {
            stopped,
            ..state(NOW - missed)
        };
        let result = state.advance_at(up_to(max), NOW).unwrap();
        assert_eq!(result, advance(missed, None));
        let result = state.advance_at(up_to(max - 1), NOW);
        let Err(ClockError::TooLong {
            passed, stopped, ..
        }) = result
        else {
            panic!("{result:?}");
        };
        assert_eq!(passed, Duration::from_nanos(missed));
        assert_eq!(stopped, state.stopped());
        // Nobody asks for more, or it is not possible.
        for (time, now, behind) in [
            (GuestTime::Saved, NOW, None),
            (up_to(0), NOW - missed - 1, Some(1)),
        ] {
            let result = state.advance_at(time, now).unwrap();
            assert_eq!(result, advance(0, behind));
        }
    }
    // Damaged data.
    for stopped in [MAX_TIME + 1, u64::MAX] {
        let state = ClockState {
            stopped,
            ..state(NOW)
        };
        for time in [GuestTime::Saved, up_to(u64::MAX)] {
            let result = state.advance_at(time, NOW);
            assert!(matches!(result, Err(ClockError::TooLarge(_))), "{result:?}");
        }
    }
    let mut longest = state(NOW);
    longest.set_stopped(Duration::MAX);
    assert_eq!(longest.stopped, MAX_TIME);
    longest.advance_at(GuestTime::Saved, NOW).unwrap();
    // No guest can have run that long. This is found before anything is set.
    let old = ClockState {
        kvmclock: MAX_TIME - HOUR,
        ..state(NOW - HOUR - 1)
    };
    let any = GuestTime::Real { max: Duration::MAX };
    let result = old.advance_at(any, NOW);
    assert!(matches!(result, Err(ClockError::TooLarge("kvmclock"))));
    old.advance_at(any, NOW - 1).unwrap();
}

/// KVM wrote these pages, on Linux 7.0 and 6.12 with a host of 3,092,673 or 3,092,672 kHz. There is
/// no other way to know them, so a change of the calculation has to fit to them too.
#[test]
fn the_rate_of_the_page_is_the_one_of_kvm() {
    const HOST: u32 = 3_092_673;
    for (khz, is_scaled, multiplier, shift) in [
        (HOST, false, 2_777_511_425, -1),
        // KVM ignores this difference, so the page has the frequency of the host.
        (HOST + 300, false, 2_777_511_425, -1),
        // The ratio is exactly 2.
        (2 * HOST, true, 2_777_511_425, -2),
        (500_000, true, 2_147_487_942, 2),
        (1_000_000, true, 2_147_485_795, 1),
        (1_000_001, true, 1 << 31, 1),
        (1_048_576, true, 4_096_003_906, 0),
        (2_000_000, true, 2_147_484_721, 0),
        (2_000_001, true, 1 << 31, 0),
        (2_900_000, true, 2_962_047_432, -1),
        (4_000_000, true, 2_147_484_184, -1),
        (4_000_001, true, 1 << 31, -1),
        (4_294_968, true, 4_000_000_275, -2),
        (8_000_001, true, 1 << 31, -2),
    ] {
        let rate = PageRate::new(page_khz(khz, HOST, is_scaled).unwrap());
        assert_eq!(rate, Some(PageRate { multiplier, shift }), "{khz} kHz");
    }
    // A half is exact too.
    assert_eq!(page_khz(1_546_336, 3_092_672, true), Some(1_546_336));
}

#[test]
fn every_frequency_but_0_has_a_rate() {
    let powers = (0..32).map(|bit| 1u32 << bit);
    for khz in powers.flat_map(|n| [n, n + 1, n - 1]).chain([u32::MAX]) {
        let Some(rate) = PageRate::new(khz) else {
            assert_eq!(khz, 0);
            continue;
        };
        // For one second. Only the multiplier is rounded, by less than 1 of 2^31.
        let second = rate.nanoseconds(u128::from(khz) * 1000).unwrap();
        assert!(
            (999_999_998..=1_000_000_000).contains(&second),
            "{khz} kHz: {second}"
        );
    }
    assert_eq!(PageRate::new(0), None);
}

fn saved_clocks(kvmclock: u64, pm_timer: u64, [tsc_khz, host_khz]: [u32; 2]) -> ClockState {
    ClockState {
        kvmclock,
        tsc: vec![5],
        tsc_khz,
        host_khz,
        tsc_was_scaled: tsc_khz != host_khz,
        pm_timer,
        real_time: 0,
        stopped: 0,
        tsc_offsets: vec![0],
        was_common: true,
        error: 0,
    }
}

/// The page of a guest can go slower or faster than the real time. Neither may overflow, or accept
/// clocks that were refused before kvmclock was converted.
#[test]
fn the_longest_advance_is_converted() {
    const HOST: u32 = 3_092_673;
    for khz in [
        [HOST, HOST],
        [2, HOST],
        [2, 1],
        [HOST - 1, HOST],
        [u32::MAX, 1],
        [u32::MAX; 2],
    ] {
        let state = |kvmclock| saved_clocks(kvmclock, 0, khz);
        let on_page = state(0).advance_on_page(MAX_TIME).unwrap();
        // The rounding of the multiplier, and the kHz that the page of a scaled guest lacks.
        let least = MAX_TIME - (MAX_TIME >> 31) - 2;
        let most = u128::from(MAX_TIME) * u128::from(khz[0]) / u128::from(khz[0].max(2) - 1);
        assert!(
            (least..=most as u64).contains(&on_page),
            "{khz:?}: {on_page}"
        );

        let accepts = |kvmclock, advance| match state(kvmclock).check(advance) {
            Ok((set, pm_timer)) => {
                assert!(set <= MAX_TIME && pm_timer == advance);
                true
            }
            Err(ClockError::TooLarge(_)) => false,
            Err(e) => panic!("{e}"),
        };
        assert_eq!(accepts(0, MAX_TIME), on_page <= MAX_TIME, "{khz:?}");
        for advance in [1, 1_000_000_000, MAX_TIME / 2, MAX_TIME] {
            // The page of a guest with 2 kHz goes twice as fast.
            let on_page = state(0).advance_on_page(advance).unwrap();
            let limit = MAX_TIME.saturating_sub(on_page.max(advance));
            if on_page <= MAX_TIME {
                assert!(accepts(limit, advance), "{khz:?} {advance}");
            }
            assert!(!accepts(limit + 1, advance), "{khz:?} {advance}");
        }
        assert!(accepts(MAX_TIME, 0) && !accepts(MAX_TIME + 1, 0));
        assert!(!accepts(0, MAX_TIME + 1) && !accepts(0, u64::MAX) && !accepts(u64::MAX, 1));
    }
    let timer = |pm_timer, advance| saved_clocks(0, pm_timer, [HOST; 2]).check(advance);
    assert!(timer(MAX_TIME - 5, 5).is_ok());
    let result = timer(MAX_TIME - 5, 6);
    assert!(matches!(
        result,
        Err(ClockError::TooLarge("power management timer"))
    ));
    // No VM can have these, except a scaled one with 1 kHz.
    for khz in [[HOST, 0], [0, HOST], [1, HOST]] {
        for advance in [0, MAX_TIME] {
            let result = saved_clocks(0, 0, khz).check(advance);
            assert!(
                matches!(result, Err(ClockError::Impossible { .. })),
                "{khz:?}"
            );
        }
    }
}

/// Without scaling, the TSC goes as fast as the one of the host, although the guest was told another
/// frequency. This does not need a host whose clock is the TSC.
#[test]
fn a_frequency_that_is_not_corrected_does_not_change_the_advance() {
    const HOST: u32 = 3_092_673;
    const ADVANCE: u64 = 600_000_000_000;
    for guest in [HOST - 300, HOST, HOST + 300] {
        let state = ClockState {
            tsc_was_scaled: false,
            ..saved_clocks(0, 0, [guest, HOST])
        };
        // Only the rounding of the multiplier, which is below 1 of 2^31.
        let (set, _) = state.check(ADVANCE).unwrap();
        assert!((ADVANCE - 280..=ADVANCE).contains(&set), "{guest}: {set}");
    }
}

/// So the difference between kvmclock and the real time does not change by how much a later restore
/// advances the clocks.
#[test]
fn the_advance_does_not_depend_on_the_clocks_of_the_guest() {
    const SECOND: u64 = 1_000_000_000;
    for kvmclock in [0, 5 * SECOND, 5 * SECOND + 300, MAX_TIME / 2] {
        let state = ClockState {
            real_time: 100 * SECOND,
            ..saved_clocks(kvmclock, 7, [2_900_000, 3_092_673])
        };
        let advance = state.advance_at(GuestTime::REAL, 200 * SECOND).unwrap();
        assert_eq!(advance.time, Duration::from_secs(100));
        let (set, pm_timer) = state.check(100 * SECOND).unwrap();
        // 1 of 2,899,999 more, less the rounding of the multiplier, which is below 1 of 2^31.
        let on_page = (100 * SECOND + 34_482 - 47)..=(100 * SECOND + 34_483);
        assert!(on_page.contains(&(set - kvmclock)), "{}", set - kvmclock);
        assert_eq!(pm_timer, 100 * SECOND + 7);
    }
}

const SECOND: u64 = 1_000_000_000;
const DAY: u64 = 24 * 3600 * SECOND;
const YEAR: u64 = 365 * DAY;
const HOST_KHZ: u32 = 3_092_673;

/// The clocks of a scaled guest whose page KVM wrote when kvmclock was `start`. It has run for `time`
/// since then.
fn scaled_guest(khz: u32, start: u64, time: u64) -> (ClockState, GuestPage) {
    const TSC: u64 = 1_000_000;
    let mut state = saved_clocks(start + time, 0, [khz, HOST_KHZ]);
    state.tsc = vec![TSC + cycles(time, khz) as u64];
    let rate = PageRate::new(page_khz(khz, HOST_KHZ, true).unwrap()).unwrap();
    let page = GuestPage {
        version: 2,
        tsc: TSC,
        time: start,
        rate,
        flags: GuestPage::TSC_STABLE,
    };
    (state, page)
}

fn ahead(state: &ClockState, pages: &[GuestPage]) -> u64 {
    state.ahead_on(&GuestPages(pages.iter().copied().map(Some).collect()))
}

#[test]
fn kvmclock_goes_on_from_the_last_time_on_the_page() {
    for khz in [1_000_003, 2_900_000, 5_000_000] {
        for start in [0, 5 * SECOND, YEAR] {
            for time in [0, SECOND, 3600 * SECOND, DAY, YEAR, 10 * YEAR] {
                let (state, page) = scaled_guest(khz, start, time);
                let result = ahead(&state, &[page]);
                // The page has 1 kHz less, and its multiplier is rounded down.
                let most = time / u64::from(khz - 1);
                let least = most.saturating_sub(time >> 31).saturating_sub(2);
                assert!(
                    (least..=most + 2).contains(&result),
                    "{khz} kHz, {start}, {time}: {result}, not {least} to {most}"
                );
                let time_on_page = page.time_at(state.tsc[0], page.rate).unwrap();
                assert!(state.kvmclock + result >= time_on_page);
                // The limit is for a guest whose page is as old as its kvmclock.
                let limit = state.most_ahead().unwrap();
                assert!(result <= limit, "{result} {limit}");
                assert!(
                    limit <= state.kvmclock / u64::from(khz - 1) + state.kvmclock / (1 << 31) + 11
                );
            }
        }
    }
    // An exact ratio has no difference, and neither has a guest without scaling.
    let (state, page) = scaled_guest(2 * HOST_KHZ, 0, YEAR);
    assert!(ahead(&state, &[page]) <= 2);
    let (mut state, mut page) = scaled_guest(2_900_000, 0, DAY);
    assert!(ahead(&state, &[page]) > SECOND / 100);
    state.was_common = false;
    assert_eq!(ahead(&state, &[page]), 0);
    state.was_common = true;
    state.tsc_was_scaled = false;
    (state.tsc_khz, page.rate) = (HOST_KHZ, PageRate::new(HOST_KHZ).unwrap());
    assert_eq!(ahead(&state, &[page]), 0);
    (page.tsc, page.time) = (state.tsc[0], state.kvmclock + 20);
    assert_eq!(ahead(&state, &[page]), 0);
}

/// The advance is added once, and the PM timer does not depend on the page. A clock that is too large only
/// with the page is no error.
#[test]
fn a_page_changes_only_kvmclock_and_refuses_no_guest() {
    let (mut state, page) = scaled_guest(2_900_000, 0, DAY);
    state.pm_timer = 7;
    let difference = ahead(&state, &[page]);
    let (none, pages) = (NO_PAGES, GuestPages(vec![Some(page)]));
    for advance in [0, 600 * SECOND, 30 * DAY] {
        let (kvmclock, pm_timer) = state.restored_values(&none, advance).unwrap();
        assert_eq!((kvmclock, pm_timer), state.check(advance).unwrap());
        let with_page = state.restored_values(&pages, advance).unwrap();
        assert_eq!(with_page, (kvmclock + difference, pm_timer));
    }
    let latest = GuestPage {
        tsc: state.tsc[0],
        time: MAX_TIME,
        ..page
    };
    let pages = GuestPages(vec![Some(latest)]);
    for (below, expected) in [(5, MAX_TIME), (0, MAX_TIME)] {
        state.kvmclock = MAX_TIME - below;
        assert_eq!(state.restored_values(&pages, 0).unwrap().0, expected);
    }
    let later = GuestPage {
        time: MAX_TIME + 1,
        ..latest
    };
    state.kvmclock = MAX_TIME - 5;
    assert_eq!(state.ahead_on(&GuestPages(vec![Some(later)])), 6);
    let values = state.restored_values(&GuestPages(vec![Some(later)]), 0);
    assert_eq!(values.unwrap().0, MAX_TIME - 5);
}

/// Each restore begins at the time of the page, so what the limit allows grows in the same way as the
/// difference.
#[test]
fn many_restores_never_reach_the_limit() {
    for khz in [1_000_003, 2_900_000, 5_000_000] {
        let (mut start, mut real) = (0, 0);
        for n in 0..1_000u64 {
            let time = [0, 1, SECOND, DAY, 30 * DAY][(n % 5) as usize];
            real += time;
            let (state, page) = scaled_guest(khz, start, time);
            let on_page = page.time_at(state.tsc[0], page.rate).unwrap();
            start = state.kvmclock + ahead(&state, &[page]);
            assert!(start >= on_page, "{khz} kHz, {n}: {start} {on_page}");
            assert!(start - on_page <= 2, "{khz} kHz, {n}: {start} {on_page}");
        }
        // As if it had run all the time.
        let rate = scaled_guest(khz, 0, 0).1.rate;
        let all = rate.nanoseconds(cycles(real, khz)).unwrap();
        assert!(start.abs_diff(all) <= 2_000, "{khz} kHz: {start} {all}");
    }
}

/// A guest can write anything to its pages. Only kvmclock depends on them, and only within the limit.
#[test]
fn pages_that_kvm_would_not_write_do_not_count() {
    let (state, page) = scaled_guest(2_900_000, 0, DAY);
    let right = ahead(&state, &[page]);
    let most = state.most_ahead().unwrap();
    assert!(right > 0 && most < SECOND / 30);
    let rate = |change: fn(&mut PageRate)| {
        let mut rate = page.rate;
        change(&mut rate);
        rate
    };
    let wrong = [
        GuestPage { version: 0, ..page },
        GuestPage { version: 3, ..page },
        GuestPage { flags: 0, ..page },
        GuestPage {
            flags: !GuestPage::TSC_STABLE,
            ..page
        },
        GuestPage {
            rate: rate(|r| r.multiplier += 1),
            ..page
        },
        GuestPage {
            rate: rate(|r| r.multiplier = u32::MAX),
            ..page
        },
        GuestPage {
            rate: rate(|r| r.shift = i8::MIN),
            ..page
        },
        GuestPage {
            rate: rate(|r| r.shift = i8::MAX),
            ..page
        },
        // After the save.
        GuestPage {
            tsc: state.tsc[0] + 1,
            ..page
        },
        GuestPage {
            tsc: u64::MAX,
            ..page
        },
        // Too early or too late.
        GuestPage {
            time: most + 1_000,
            ..page
        },
        GuestPage {
            time: u64::MAX,
            ..page
        },
        GuestPage {
            time: u64::MAX - DAY,
            ..page
        },
        GuestPage {
            time: 0,
            tsc: state.tsc[0],
            ..page
        },
    ];
    for wrong in wrong {
        assert_eq!(ahead(&state, &[wrong]), 0, "{wrong:?}");
    }
    // Any number that the guest can choose.
    for time in (0..64).map(|bit| 1u64 << bit) {
        for tsc in [0, page.tsc, state.tsc[0]] {
            for time in [time, state.kvmclock + time.min(DAY), state.kvmclock + most] {
                let result = ahead(&state, &[GuestPage { time, tsc, ..page }]);
                assert!(result <= most, "{time} {tsc}: {result}");
            }
        }
    }
    let highest = GuestPage {
        time: state.kvmclock + most,
        tsc: state.tsc[0],
        ..page
    };
    assert_eq!(ahead(&state, &[highest]), most);

    // The largest and the smallest values of the saved data.
    for kvmclock in [0, 1, MAX_TIME, u64::MAX] {
        for khz in [0, 1, 2, u32::MAX] {
            for tsc in [0, u64::MAX] {
                let mut state = saved_clocks(kvmclock, 0, [khz, HOST_KHZ]);
                state.tsc = vec![tsc];
                let Some(rate) = khz.checked_sub(1).and_then(PageRate::new) else {
                    assert_eq!(ahead(&state, &[page]), 0);
                    continue;
                };
                for time in [0, kvmclock, u64::MAX] {
                    let result = ahead(
                        &state,
                        &[GuestPage {
                            rate,
                            tsc: 0,
                            time,
                            ..page
                        }],
                    );
                    assert!(result <= state.most_ahead().unwrap_or(0));
                }
            }
        }
    }
}

/// The page of a vCPU that did not run is from before KVM has written the others again.
#[test]
fn the_newest_page_counts() {
    let (mut state, old) = scaled_guest(2_900_000, 0, DAY);
    // After half of the time, KVM has begun again at its own kvmclock.
    let newer = GuestPage {
        tsc: old.tsc + cycles(DAY / 2, 2_900_000) as u64,
        time: DAY / 2,
        ..old
    };
    let (by_old, by_newer) = (ahead(&state, &[old]), ahead(&state, &[newer]));
    assert!(
        by_newer > 0 && by_old > by_newer * 19 / 10,
        "{by_old} {by_newer}"
    );

    state.tsc = vec![state.tsc[0]; 4];
    let all = |pages: [Option<GuestPage>; 4]| state.ahead_on(&GuestPages(pages.to_vec()));
    assert_eq!(all([Some(old), Some(newer), None, Some(old)]), by_newer);
    assert_eq!(all([Some(newer), Some(old), Some(newer), None]), by_newer);
    assert_eq!(all([None, None, Some(old), None]), by_old);
    assert_eq!(all([None; 4]), 0);
    // An even newer one that KVM did not write changes nothing.
    let wrong = GuestPage {
        tsc: newer.tsc + 1,
        time: u64::MAX,
        ..newer
    };
    assert_eq!(all([Some(wrong), Some(newer), Some(old), None]), by_newer);
    let wrong = GuestPage { time: 0, ..wrong };
    assert_eq!(all([Some(wrong), Some(newer), Some(old), None]), by_newer);
    // The newest one can be exactly right.
    let now = GuestPage {
        tsc: state.tsc[0],
        time: DAY,
        ..old
    };
    assert_eq!(all([Some(now), Some(old), Some(newer), None]), 0);
    let rounded = GuestPage {
        time: DAY - 1,
        ..now
    };
    assert_eq!(all([Some(rounded), Some(old), Some(newer), None]), 0);
    // Each page counts up to the TSC of its own vCPU.
    state.tsc[1] = old.tsc;
    let pages = GuestPages(vec![None, Some(old), None, None]);
    assert_eq!(state.ahead_on(&pages), 0);
}

#[test]
fn a_page_is_only_read_from_one_page_of_ram() {
    const MIB: u64 = 1 << 20;
    let ranges = [(0, 0xa_0000), (MIB, 3 * MIB), (8 * MIB, MIB)];
    let ranges = ranges.map(|(start, len)| AddressRange::new(start, len).unwrap());
    let ram = GuestMemory::new(&ranges).unwrap();
    let mut bytes = [0; GuestPage::LEN];
    bytes[..4].copy_from_slice(&0x0403_0201u32.to_le_bytes());
    bytes[4..8].fill(0xee);
    bytes[8..16].copy_from_slice(&0x1817_1615_1413_1211u64.to_le_bytes());
    bytes[16..24].copy_from_slice(&0x2827_2625_2423_2221u64.to_le_bytes());
    bytes[24..28].copy_from_slice(&0x3433_3231u32.to_le_bytes());
    bytes[28..].copy_from_slice(&[0xff, 1, 0xee, 0xee]);
    let page = GuestPage {
        version: 0x0403_0201,
        tsc: 0x1817_1615_1413_1211,
        time: 0x2827_2625_2423_2221,
        rate: PageRate {
            multiplier: 0x3433_3231,
            shift: -1,
        },
        flags: 1,
    };
    for address in [
        0,
        4,
        0x1000,
        0x1fe0,
        0xa_0000 - 32,
        MIB,
        4 * MIB - 32,
        8 * MIB,
        9 * MIB - 32,
    ] {
        ram.write(address, &bytes).unwrap();
        // Several vCPUs can have the same one.
        for _ in 0..2 {
            assert_eq!(
                GuestPage::copy(&ram, address | 1),
                Some(page),
                "{address:#x}"
            );
        }
        assert_eq!(GuestPage::copy(&ram, address), None, "it is disabled");
        assert_eq!(GuestPage::copy(&ram, address | 3), None, "{address:#x}");
    }
    for address in [
        // From one page to the next one, and over the end of the RAM.
        0x1fe4,
        0xa_0000 - 28,
        4 * MIB - 4,
        9 * MIB - 28,
        // No RAM: the hole, behind it, the LAPIC, the firmware, and addresses that do not exist.
        0xa_0000,
        4 * MIB,
        9 * MIB,
        0xfee0_0000,
        0xffff_0000,
        1 << 52,
        u64::MAX - 31,
        u64::MAX - 3,
    ] {
        assert_eq!(GuestPage::copy(&ram, address | 1), None, "{address:#x}");
    }
}
