use std::cell::RefCell;
use std::fs::OpenOptions;

use super::*;

thread_local! {
    /// The operations of all `ioctl` of this thread.
    pub(super) static CALLS: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
}

/// A file whose driver knows none of the operations.
fn null() -> File {
    let mut options = OpenOptions::new();
    options.read(true).write(true).open("/dev/null").unwrap()
}

/// `/dev/null` refuses all of them, so this shows the numbers and the errors, and nothing else.
#[test]
fn each_method_is_its_own_operation() {
    // SAFETY: this driver refuses the operations without a look at the argument.
    let (device, iommufd) = unsafe { (KernelDevice::new(null()), KernelIommufd::new(null())) };
    let request = Triggers {
        index: 0,
        start: 0,
        eventfds: &[],
    };
    let mut answer = Answer::new(64);
    let results = [
        device.bind(iommufd.descriptor(), &mut DeviceBindIommufd::default()),
        device.info(&mut DeviceInfo::default()),
        device.region_info(&mut answer),
        device.irq_info(&mut IrqInfo::default()),
        device.set_irqs(&request),
        device.reset(),
        device.hot_reset_info(&mut answer),
        device.hot_reset(&PciHotReset::default()),
        device.attach(&mut DeviceAttachIommufdPt::default()),
        device.detach(&DeviceDetachIommufdPt::default()),
        iommufd.create_ioas(&mut IoasAlloc::default()),
        iommufd.allow_iovas(1, &[IovaRange::default()]),
        // SAFETY: there is no memory.
        unsafe { iommufd.map(&mut IoasMap::default()) },
        iommufd.unmap(&mut IoasUnmap::default()),
    ];
    for result in results {
        let error = result.unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOTTY));
    }
    let expected = [
        uapi::DEVICE_BIND_IOMMUFD,
        uapi::DEVICE_GET_INFO,
        uapi::DEVICE_GET_REGION_INFO,
        uapi::DEVICE_GET_IRQ_INFO,
        uapi::DEVICE_SET_IRQS,
        uapi::DEVICE_RESET,
        uapi::DEVICE_GET_PCI_HOT_RESET_INFO,
        uapi::DEVICE_PCI_HOT_RESET,
        uapi::DEVICE_ATTACH_IOMMUFD_PT,
        uapi::DEVICE_DETACH_IOMMUFD_PT,
        uapi::IOAS_ALLOC,
        uapi::IOAS_ALLOW_IOVAS,
        uapi::IOAS_MAP,
        uapi::IOAS_UNMAP,
    ];
    assert_eq!(CALLS.take(), expected);
    assert_eq!(iommufd.descriptor().as_raw_fd(), iommufd.0.as_raw_fd());
    let mut request = DeviceBindIommufd::default();
    let result = device.bind(iommufd.descriptor(), &mut request);
    result.unwrap_err();
    assert_eq!(request.iommufd, iommufd.0.as_raw_fd());
}

/// The kernel uses this many bytes, so a wrong number would let it write to other memory.
#[test]
fn the_kernel_learns_the_size_of_each_argument() {
    // SAFETY: as above.
    let (device, iommufd) = unsafe { (KernelDevice::new(null()), KernelIommufd::new(null())) };
    macro_rules! size {
        ($type:ident, $field:ident, $call:expr) => {{
            let mut request = $type {
                $field: 0xffff,
                ..$type::default()
            };
            let call: fn(&_, &mut $type) -> io::Result<()> = $call;
            call(&(&device, &iommufd), &mut request).unwrap_err();
            assert_eq!(request.$field as usize, size_of::<$type>());
        }};
    }
    type Both<'a> = (&'a KernelDevice, &'a KernelIommufd);
    size!(DeviceBindIommufd, argsz, |b: &Both, r| b
        .0
        .bind(b.1.descriptor(), r));
    size!(DeviceInfo, argsz, |b: &Both, r| b.0.info(r));
    size!(IrqInfo, argsz, |b: &Both, r| b.0.irq_info(r));
    size!(DeviceAttachIommufdPt, argsz, |b: &Both, r| b.0.attach(r));
    size!(IoasAlloc, size, |b: &Both, r| b.1.create_ioas(r));
    // SAFETY: there is no memory.
    size!(IoasMap, size, |b: &Both, r| unsafe { b.1.map(r) });
    size!(IoasUnmap, size, |b: &Both, r| b.1.unmap(r));

    for call in [DeviceCalls::region_info, DeviceCalls::hot_reset_info] {
        let mut answer = Answer::new(100);
        answer.bytes_mut().fill(0xff);
        call(&device, &mut answer).unwrap_err();
        assert_eq!(answer.bytes()[..4], 100_u32.to_ne_bytes());
        assert_eq!(answer.bytes()[4..], [0xff; 96]);
    }
}

#[test]
fn the_eventfds_follow_the_structure() {
    let file = null();
    let encode = |start, eventfds: &[_]| {
        let index = uapi::PCI_MSIX_IRQ_INDEX;
        let request = Triggers {
            index,
            start,
            eventfds,
        };
        request.encode().unwrap()
    };
    let number = file.as_raw_fd() as u32;
    let request = encode(3, &[None, Some(file.as_fd())]);
    // DATA_EVENTFD and ACTION_TRIGGER
    assert_eq!(request, [28, 0x24, 2, 3, 2, u32::MAX, number]);
    // DATA_NONE and ACTION_TRIGGER, without a vector, disable all of them.
    assert_eq!(encode(0, &[]), [20, 0x21, 2, 0, 0]);
}

#[test]
fn registers_are_read_and_written_at_an_offset() {
    let directory = crate::directory::Directory::new_in(&std::env::temp_dir());
    let path = directory.0.join("device");
    std::fs::write(&path, [1, 2, 3, 4, 5]).unwrap();
    let mut options = OpenOptions::new();
    let file = options.read(true).write(true).open(&path).unwrap();
    // SAFETY: this only reads and writes, which every file can do.
    let device = unsafe { KernelDevice::new(file) };
    let mut data = [0; 2];
    assert_eq!(device.read(1, &mut data).unwrap(), 2);
    assert_eq!(data, [2, 3]);
    assert_eq!(device.write(3, &[8, 9]).unwrap(), 2);
    assert_eq!(std::fs::read(&path).unwrap(), [1, 2, 3, 8, 9]);
    assert_eq!(device.read(4, &mut data).unwrap(), 1);
}
