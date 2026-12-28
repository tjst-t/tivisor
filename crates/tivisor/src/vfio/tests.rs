//! With simulated devices. This shows what TiVisor does, not what the kernel does.

#![expect(clippy::single_range_in_vec_init, reason = "these are lists of ranges")]

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::thread;

use super::*;
use crate::mock_vfio::{Call, DeviceOptions, Fault, Kind, MockHost, hot_reset_answer};
use uapi::PciDependentDevice;

/// Memory for tests. No device changes it, so it can be freed.
struct Pages(Vec<AtomicU8>);

impl Pages {
    fn new(count: usize) -> Self {
        let zeros = std::iter::repeat_with(AtomicU8::default);
        Self(zeros.take((count + 1) * 0x1000).collect())
    }

    fn memory(&self) -> &[AtomicU8] {
        let start = self.0.as_ptr().align_offset(0x1000);
        &self.0[start..][..self.0.len() - 0x1000]
    }
}

struct Setup {
    host: Arc<MockHost>,
    iommu: Arc<Iommu>,
    device: Device,
}

impl Setup {
    fn new(options: DeviceOptions) -> Self {
        let host = MockHost::new();
        let iommu = Arc::new(Iommu::new(host.open_iommufd()).unwrap());
        let device = Device::bind(host.add_device(options), &iommu).unwrap();
        host.take_calls();
        Self {
            host,
            iommu,
            device,
        }
    }

    fn map(&self, pages: &Pages, address: u64) -> Result<(), DmaMayContinue> {
        // SAFETY: a simulated device does not change it.
        unsafe { self.iommu.map(pages.memory(), address) }
    }

    fn set_bus_master(&self, is_on: bool) {
        let config = self.device.region(RegionKind::Config).unwrap();
        config.write(4, &[if is_on { 4 } else { 0 }, 0]).unwrap();
    }

    /// Makes the next call of this kind fail.
    fn fail(&self, kind: Kind, errno: i32) {
        self.host.add_fault(kind, 0, Fault::Fail(errno));
    }

    fn answer(&self, kind: Kind, number: u64) {
        self.host.add_fault(kind, 0, Fault::Number(number));
    }
}

fn errno(error: &VfioError) -> i32 {
    match error {
        VfioError::Refused { source, .. } => source.raw_os_error().unwrap(),
        other => panic!("{other}"),
    }
}

fn problem(error: VfioError) -> &'static str {
    match error {
        VfioError::WrongAnswer { problem, .. } => problem,
        other => panic!("{other}"),
    }
}

fn eventfd() -> OwnedFd {
    // SAFETY: the call has no memory operand.
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    assert!(fd >= 0);
    // SAFETY: it was just created and has no other owner.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

fn count(eventfd: &OwnedFd) -> u64 {
    let mut count = [0; 8];
    let mut file = File::from(eventfd.try_clone().unwrap());
    match file.read_exact(&mut count) {
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => 0,
        result => result.map(|()| u64::from_ne_bytes(count)).unwrap(),
    }
}

/// The steps of the first start and of a reset in S-D5, without those of KVM.
#[test]
fn the_calls_are_in_the_order_of_the_caller() {
    let host = MockHost::new();
    let iommu = Arc::new(Iommu::new(host.open_iommufd()).unwrap());
    let device = host.add_device(DeviceOptions::default());
    let device = Device::bind(device, &iommu).unwrap();
    device.reset().unwrap();
    iommu.allow(&[0..=0x1fff]).unwrap();
    device.attach().unwrap();
    let (old, new) = (Pages::new(2), Pages::new(2));
    // SAFETY: a simulated device does not change it.
    unsafe { iommu.map(old.memory(), 0) }.unwrap();

    let setup = Setup {
        host,
        iommu,
        device,
    };
    let master = |is_on: bool| Call::Write {
        region: 7,
        offset: 4,
        data: vec![if is_on { 4 } else { 0 }, 0],
    };
    let of_device = |call| (Some(0), call);
    let ranges = vec![(0, 0x1fff)];
    let mapping = Call::Map {
        address: 0,
        len: 0x2000,
    };
    let expected = [
        (None, Call::CreateIoas),
        of_device(Call::Bind),
        of_device(Call::Info),
        of_device(Call::Reset),
        (None, Call::Allow { ranges }),
        of_device(Call::Attach),
        (None, mapping.clone()),
    ];
    assert_eq!(setup.host.take_calls(), expected);

    let target = |address| setup.host.dma_target(0, address);
    assert_eq!(target(0x1234), None);
    setup.set_bus_master(true);
    let address = |pages: &Pages, offset| Some(pages.memory().as_ptr() as u64 + offset);
    assert_eq!(target(0x1234), address(&old, 0x1234));
    assert_eq!(target(0x2000), None);
    setup.host.take_calls();

    setup.set_bus_master(false);
    setup.device.reset().unwrap();
    setup.device.detach().unwrap();
    setup.iommu.unmap(0..=0x1fff, 0x2000).unwrap();
    assert_eq!(setup.host.mapped_bytes(), 0);
    setup.device.attach().unwrap();
    setup.map(&new, 0).unwrap();
    let config = Call::RegionInfo { index: 7 };
    let expected = [
        of_device(config),
        of_device(master(false)),
        of_device(Call::Reset),
        of_device(Call::Detach),
        (
            None,
            Call::Unmap {
                address: 0,
                len: 0x2000,
            },
        ),
        of_device(Call::Attach),
        (None, mapping),
    ];
    assert_eq!(setup.host.take_calls(), expected);
    setup.set_bus_master(true);
    assert_eq!(target(0), address(&new, 0));
}

#[test]
fn a_device_is_bound_before_everything_else() {
    let host = MockHost::new();
    let iommu = Arc::new(Iommu::new(host.open_iommufd()).unwrap());
    let calls = host.add_device(DeviceOptions::default());
    assert!(calls.reset().is_err());
    host.take_calls();

    host.add_fault(Kind::Bind, 0, Fault::Fail(libc::EBUSY));
    let error = Device::bind(calls.clone(), &iommu).unwrap_err();
    assert_eq!(errno(&error), libc::EBUSY);
    // Nothing follows a failure, and it is not repeated.
    assert_eq!(host.take_kinds(), [Kind::Bind]);
    for wrong in [0, u64::from(u32::MAX)] {
        let host = MockHost::new();
        let iommu = Arc::new(Iommu::new(host.open_iommufd()).unwrap());
        host.add_fault(Kind::Bind, 0, Fault::Number(wrong));
        let calls = host.add_device(DeviceOptions::default());
        let error = Device::bind(calls, &iommu).unwrap_err();
        assert_eq!(problem(error), "this cannot be the number of a device");
    }
    Device::bind(calls, &iommu).unwrap();
}

/// See the table at the start of the module.
#[test]
fn only_some_calls_are_repeated_after_a_signal() {
    let setup = Setup::new(DeviceOptions::default());
    let Setup {
        host,
        iommu,
        device,
    } = &setup;
    let config = device.region(RegionKind::Config).unwrap();
    host.take_calls();

    let twice = |kind, call: &dyn Fn() -> Result<(), VfioError>| {
        setup.fail(kind, libc::EINTR);
        call().unwrap();
        assert_eq!(host.take_kinds(), [kind; 2]);
    };
    twice(Kind::RegionInfo, &|| {
        device.region(RegionKind::Rom).map(drop)
    });
    twice(Kind::InterruptInfo, &|| {
        device.interrupts(InterruptKind::Msix).map(drop)
    });
    twice(Kind::HotResetInfo, &|| device.check_hot_reset());
    twice(Kind::Read, &|| config.read(0, &mut [0; 4]));
    twice(Kind::Write, &|| config.write(4, &[0; 2]));

    let once = |kind, call: &dyn Fn() -> Result<(), VfioError>| {
        setup.fail(kind, libc::EINTR);
        assert_eq!(errno(&call().unwrap_err()), libc::EINTR);
        let calls = host.take_kinds();
        assert_eq!(calls.iter().filter(|&&k| k == kind).count(), 1);
    };
    once(Kind::Reset, &|| device.reset());
    once(Kind::HotReset, &|| device.hot_reset());
    once(Kind::Attach, &|| device.attach());
    once(Kind::Detach, &|| device.detach().map_err(|e| e.0));
    once(Kind::Allow, &|| iommu.allow(&[0..=0xfff]));
    once(Kind::SetInterrupts, &|| {
        device.disable_interrupts(InterruptKind::Msix)
    });
    let pages = Pages::new(1);
    once(Kind::Map, &|| setup.map(&pages, 0).map_err(|e| e.0));
    setup.map(&pages, 0).unwrap();
    host.take_calls();
    once(Kind::Unmap, &|| {
        iommu.unmap(0..=0xfff, 0x1000).map_err(|e| e.0)
    });
    let new = MockHost::new();
    new.add_fault(Kind::CreateIoas, 0, Fault::Fail(libc::EINTR));
    let error = Iommu::new(new.open_iommufd()).unwrap_err();
    assert_eq!(errno(&error), libc::EINTR);
    let iommu = Arc::new(Iommu::new(new.open_iommufd()).unwrap());
    let calls = new.add_device(DeviceOptions::default());
    new.add_fault(Kind::Bind, 0, Fault::Fail(libc::EINTR));
    let error = Device::bind(calls.clone(), &iommu).unwrap_err();
    assert_eq!(errno(&error), libc::EINTR);
    new.take_calls();
    new.add_fault(Kind::Info, 0, Fault::Fail(libc::EINTR));
    Device::bind(calls, &iommu).unwrap();
    assert_eq!(new.take_kinds(), [Kind::Bind, Kind::Info, Kind::Info]);
}

/// The caller has to keep the memory, because the type of the error says so.
#[test]
fn unmapping_succeeds_only_for_all_bytes() {
    let setup = Setup::new(DeviceOptions::default());
    let pages = [Pages::new(1), Pages::new(2)];
    setup.map(&pages[0], 0x1000).unwrap();
    setup.map(&pages[1], 0x1_0000).unwrap();

    let wrong = "another number of bytes is unmapped";
    for bytes in [0, 0x1000, 0x4000] {
        let setup = Setup::new(DeviceOptions::default());
        setup.map(&pages[1], 0).unwrap();
        setup.answer(Kind::Unmap, bytes);
        let error = setup.iommu.unmap(0..=0xffff, 0x2000).unwrap_err();
        assert_eq!(problem(error.0), wrong);
    }
    // One of the ranges does not cover a mapping.
    let error = setup.iommu.unmap(0..=0x1_0fff, 0x3000).unwrap_err();
    assert!(errno(&error.0) > 0);
    assert_eq!(setup.host.mapped_bytes(), 0x3000);
    setup.host.take_calls();
    setup.iommu.unmap(0..=u64::MAX, 0x3000).unwrap();
    assert_eq!(setup.host.mapped_bytes(), 0);
    let everything = Call::Unmap {
        address: 0,
        len: u64::MAX,
    };
    assert_eq!(setup.host.take_calls(), [(None, everything)]);
}

#[test]
fn a_mapping_must_be_where_the_caller_wants_it() {
    let setup = Setup::new(DeviceOptions::default());
    let pages = Pages::new(1);
    setup.answer(Kind::Map, 0x5000);
    let error = setup.map(&pages, 0x1000).unwrap_err();
    assert_eq!(problem(error.0), "the memory is at another address");
    setup.fail(Kind::Map, libc::ENOMEM);
    let error = setup.map(&pages, 0x2000).unwrap_err();
    assert_eq!(errno(&error.0), libc::ENOMEM);
}

#[test]
fn impossible_requests_do_not_reach_the_kernel() {
    let setup = Setup::new(DeviceOptions {
        flags: uapi::DEVICE_FLAGS_PCI,
        ..DeviceOptions::default()
    });
    let Setup {
        host,
        iommu,
        device,
    } = &setup;
    let config = device.region(RegionKind::Config).unwrap();
    let missing = device.region(RegionKind::Bar(1)).unwrap();
    let vector = [None; 2];
    let vectors = vec![None; 2049];
    host.take_calls();
    let pages = Pages::new(1);
    let last_page = u64::MAX - 0xfff;
    #[expect(clippy::reversed_empty_ranges, reason = "this is the wrong request")]
    let empty = 5..=4;
    // SAFETY: a simulated device does not change it.
    let map = |memory, address| unsafe { iommu.map(memory, address) }.map_err(|e| e.0);
    let unmap = |range, mapped| iommu.unmap(range, mapped).map_err(|e| e.0);
    let enable = |kind, start, vectors| device.enable_interrupts(kind, start, vectors);
    let results = [
        device.reset(),
        device.region(RegionKind::Bar(6)).map(drop),
        config.read(0xfff, &mut [0; 2]),
        config.read(u64::MAX, &mut [0; 2]),
        config.read(0, &mut []),
        config.write(0x1000, &[0]),
        missing.read(0, &mut [0]),
        enable(InterruptKind::Msi, 0, &[]),
        enable(InterruptKind::Msi, 31, &vector),
        enable(InterruptKind::Msi, u32::MAX, &vector),
        enable(InterruptKind::Msix, 0, &vectors),
        enable(InterruptKind::Error, 0, &vector),
        enable(InterruptKind::Intx, 0, &vector[..1]),
        iommu.allow(&[]),
        iommu.allow(&[0..=1, empty.clone()]),
        map(&[], 0),
        map(pages.memory(), last_page + 0x1000 / 2),
        unmap(empty, 1),
        unmap(0..=1, 0),
        unmap(0..=u64::MAX - 1, 0x1000),
    ];
    for (index, result) in results.into_iter().enumerate() {
        let is_expected = matches!(result, Err(VfioError::WrongRequest { .. }));
        assert!(is_expected, "{index}: {result:?}");
    }
    assert_eq!(host.take_calls(), []);
    map(pages.memory(), last_page).unwrap();
}

#[test]
fn regions_are_found_and_used() {
    let areas: Vec<_> = (0..100).map(|n| (n * 0x2000, 0x1000)).collect();
    let mut options = DeviceOptions {
        areas: BTreeMap::from([(2, areas)]),
        ..DeviceOptions::default()
    };
    options.regions[2] = (uapi::REGION_INFO_FLAG_MMAP, 100 * 0x2000);
    let setup = Setup::new(options);
    let device = &setup.device;
    let bar = device.region(RegionKind::Bar(2)).unwrap();
    // The answer was too long for the first question.
    assert_eq!(setup.host.take_kinds(), [Kind::RegionInfo; 2]);
    assert_eq!(bar.size(), 100 * 0x2000);
    assert_eq!(bar.mappable().len(), 100);
    assert_eq!(bar.mappable()[99], 0xc_6000..0xc_7000);
    let first = device.region(RegionKind::Bar(0)).unwrap();
    assert_eq!(first.mappable(), [0..0x1_0000]);

    let config = device.region(RegionKind::Config).unwrap();
    let mut id = [0; 4];
    config.read(0, &mut id).unwrap();
    assert_eq!(id, [0x86, 0x80, 0x34, 0x12]);
    config.write(0xffe, &[7, 8]).unwrap();
    let mut last = [0; 2];
    config.read(0xffe, &mut last).unwrap();
    assert_eq!(last, [7, 8]);
    setup.answer(Kind::Read, 1);
    let error = config.read(0, &mut id).unwrap_err();
    assert_eq!(problem(error), "only a part was transferred");
    setup.answer(Kind::Write, 1);
    let error = config.write(0, &id).unwrap_err();
    assert_eq!(problem(error), "only a part was transferred");
}

#[test]
fn a_device_with_fewer_parts_has_empty_ones() {
    let setup = Setup::new(DeviceOptions {
        num_regions: 7,
        num_irqs: 2,
        ..DeviceOptions::default()
    });
    let size = |kind| setup.device.region(kind).unwrap().size();
    assert_eq!(size(RegionKind::Config), 0);
    let interrupts = setup.device.interrupts(InterruptKind::Msix).unwrap();
    assert_eq!(interrupts, Interrupts::default());
    assert_eq!(setup.host.take_calls(), []);
    assert_eq!(size(RegionKind::Rom), 0);
}

/// Each answer says that a longer one is necessary.
#[test]
fn an_answer_that_changes_is_not_asked_for_ever() {
    let setup = Setup::new(DeviceOptions::default());
    for passing in 0..4 {
        let info = uapi::RegionInfo {
            index: 7,
            ..uapi::RegionInfo::default()
        };
        let mut bytes = crate::mock_vfio::region_answer(info, None);
        bytes[..4].copy_from_slice(&(1000_u32 + passing).to_ne_bytes());
        let fault = Fault::Bytes(bytes);
        setup.host.add_fault(Kind::RegionInfo, 0, fault);
    }
    let error = setup.device.region(RegionKind::Config).unwrap_err();
    assert_eq!(problem(error), "its length changes each time");
}

#[test]
fn interrupts_arrive_at_their_eventfd() {
    let setup = Setup::new(DeviceOptions::default());
    let device = &setup.device;
    let found = device.interrupts(InterruptKind::Msix).unwrap();
    let expected = Interrupts {
        count: 4,
        is_fixed: true,
    };
    assert_eq!(found, expected);
    let eventfds = [eventfd(), eventfd()];
    let vectors = [Some(eventfds[0].as_fd()), None, Some(eventfds[1].as_fd())];
    let kind = InterruptKind::Msix;
    device.enable_interrupts(kind, 1, &vectors).unwrap();
    let send = |vector| setup.host.interrupt(0, uapi::PCI_MSIX_IRQ_INDEX, vector);
    assert_eq!([0, 1, 2, 3].map(send), [false, true, false, true]);
    assert_eq!([count(&eventfds[0]), count(&eventfds[1])], [1, 1]);
    assert!(send(3));
    assert_eq!([count(&eventfds[0]), count(&eventfds[1])], [0, 1]);
    device.enable_interrupts(kind, 3, &[None]).unwrap();
    assert_eq!([1, 3].map(send), [true, false]);
    // There is no way to add vectors to MSI-X here.
    device.enable_interrupts(kind, 0, &[None]).unwrap_err();
    device.disable_interrupts(kind).unwrap();
    assert!(!send(1));
    device.enable_interrupts(kind, 0, &[None]).unwrap();
}

#[test]
fn a_hot_reset_happens_only_if_all_devices_are_in_the_vm() {
    let other = |devid| PciDependentDevice {
        devid,
        bus: 0x41,
        ..PciDependentDevice::default()
    };
    let with = |reset_with| {
        Setup::new(DeviceOptions {
            reset_with,
            ..DeviceOptions::default()
        })
    };
    for number in [uapi::PCI_DEVID_NOT_OWNED, uapi::PCI_DEVID_OWNED] {
        let setup = with(vec![other(number)]);
        let error = setup.device.hot_reset().unwrap_err();
        assert!(matches!(&error, VfioError::SharedReset(others) if others.len() == 1));
        assert!(error.to_string().ends_with(" 0000:41:00.0"), "{error}");
        assert_eq!(setup.host.take_kinds(), [Kind::HotResetInfo]);
    }
    // More devices than there is room for at first.
    let setup = with(vec![other(1); 100]);
    setup.set_bus_master(true);
    setup.host.take_calls();
    setup.device.hot_reset().unwrap();
    let question = Kind::HotResetInfo;
    let expected = [question, question, question, Kind::HotReset];
    assert_eq!(setup.host.take_kinds(), expected);
    let mut command = [0; 2];
    let config = setup.device.region(RegionKind::Config).unwrap();
    config.read(4, &mut command).unwrap();
    assert_eq!(command, [0; 2]);

    let setup = with(Vec::new());
    let bytes = Fault::Bytes(hot_reset_answer(3, &[]));
    setup.host.add_fault(question, 0, bytes);
    let error = setup.device.hot_reset().unwrap_err();
    assert_eq!(problem(error), "the device itself is missing");
    // 140 bytes and then four times as many, up to 65,536.
    for _ in 0..6 {
        setup.fail(question, libc::ENOSPC);
    }
    let error = setup.device.hot_reset().unwrap_err();
    assert_eq!(errno(&error), libc::ENOSPC);
}

/// A reset can take longer than the VMM waits, and still fail then (S-D5).
#[test]
fn a_reset_can_return_late() {
    let setup = Setup::new(DeviceOptions::default());
    setup.device.attach().unwrap();
    let pages = Pages::new(1);
    setup.map(&pages, 0).unwrap();
    setup.set_bus_master(true);
    let fail = Fault::Fail(libc::ETIMEDOUT);
    for then in [Some(Box::new(fail)), None] {
        let is_failure = then.is_some();
        setup.host.add_fault(Kind::Reset, 0, Fault::Hold(then));
        thread::scope(|scope| {
            let reset = scope.spawn(|| setup.device.reset());
            setup.host.wait_until_held(Kind::Reset);
            // Until the reset has its effect, the device can still use the old RAM.
            assert!(setup.host.dma_target(0, 0).is_some());
            assert!(!reset.is_finished());
            setup.host.release(Kind::Reset);
            assert_eq!(reset.join().unwrap().is_err(), is_failure);
        });
        assert_eq!(setup.host.dma_target(0, 0).is_some(), is_failure);
    }
}

/// So the tests of S-D5 and S-D6 can see that the VMM does not touch the device then.
#[test]
fn the_simulation_finds_a_use_during_a_reset() {
    let setup = Setup::new(DeviceOptions::default());
    setup.host.add_fault(Kind::Reset, 0, Fault::Hold(None));
    thread::scope(|scope| {
        let reset = scope.spawn(|| setup.device.reset());
        setup.host.wait_until_held(Kind::Reset);
        let detach = scope.spawn(|| setup.device.detach());
        assert!(detach.join().is_err());
        // The IOMMU is not a part of the device.
        setup.iommu.allow(&[0..=0xfff]).unwrap();
        setup.host.release(Kind::Reset);
        reset.join().unwrap().unwrap();
    });
    setup.device.detach().unwrap();
}

/// An error does not always mean that nothing has happened.
#[test]
fn a_failed_detach_does_not_free_the_memory() {
    let setup = Setup::new(DeviceOptions::default());
    setup.device.attach().unwrap();
    let pages = Pages::new(1);
    setup.map(&pages, 0).unwrap();
    setup.set_bus_master(true);
    setup.fail(Kind::Detach, libc::EIO);
    let DmaMayContinue(error) = setup.device.detach().unwrap_err();
    assert_eq!(errno(&error), libc::EIO);
    assert!(setup.host.dma_target(0, 0).is_some());
    let after = Fault::FailAfter(libc::EIO);
    setup.host.add_fault(Kind::Detach, 0, after);
    setup.device.detach().unwrap_err();
    assert!(setup.host.dma_target(0, 0).is_none());
}

#[test]
fn a_device_that_cannot_use_the_ram_is_not_attached() {
    let setup = Setup::new(DeviceOptions {
        reserved: vec![(0xfee0_0000, 0xfeef_ffff)],
        ..DeviceOptions::default()
    });
    setup.iommu.allow(&[0..=0xfee0_0000]).unwrap();
    assert!(errno(&setup.device.attach().unwrap_err()) > 0);
    setup.iommu.allow(&[0..=0xfedf_ffff]).unwrap();
    setup.device.attach().unwrap();
    // Every range counts.
    let ranges = [0..=0xfff, 0xfee0_0000..=0xffff_ffff];
    assert!(errno(&setup.iommu.allow(&ranges).unwrap_err()) > 0);
}

#[test]
fn errors_name_the_operation() {
    let setup = Setup::new(DeviceOptions::default());
    setup.fail(Kind::Detach, libc::EIO);
    let error = setup.device.detach().unwrap_err();
    let expected = "devices may still use the memory of the VM: VFIO_DEVICE_DETACH_IOMMUFD_PT \
                    has failed: Input/output error (os error 5)";
    assert_eq!(error.to_string(), expected);
}
