//! The boundary to the kernel. Each method is one system call, and returns the answer of the kernel
//! as it is. A simulated device of the tests implements the same traits, so the code that checks
//! the answers is the same for both.

use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::FileExt;
use std::ptr;

use super::uapi::{
    self, DeviceAttachIommufdPt, DeviceBindIommufd, DeviceDetachIommufdPt, DeviceInfo, IoasAlloc,
    IoasAllowIovas, IoasMap, IoasUnmap, IovaRange, IrqInfo, IrqSet, PciHotReset,
};

/// What TiVisor asks a device that it opened as `/dev/vfio/devices/vfioN`.
///
/// Several threads can use it at the same time. A reset can take many seconds, and the VM can end
/// in that time.
///
/// `EINTR` is returned like any other error. [`Device`](super::Device) and
/// [`Region`](super::Region) decide what to do.
pub trait DeviceCalls: fmt::Debug + Send + Sync {
    /// `VFIO_DEVICE_BIND_IOMMUFD`. The descriptor replaces the one in the structure.
    fn bind(&self, iommufd: BorrowedFd, request: &mut DeviceBindIommufd) -> io::Result<()>;
    /// `VFIO_DEVICE_GET_INFO`
    fn info(&self, answer: &mut DeviceInfo) -> io::Result<()>;
    /// `VFIO_DEVICE_GET_REGION_INFO`
    fn region_info(&self, answer: &mut Answer) -> io::Result<()>;
    /// `VFIO_DEVICE_GET_IRQ_INFO`
    fn irq_info(&self, answer: &mut IrqInfo) -> io::Result<()>;
    /// `VFIO_DEVICE_SET_IRQS`
    fn set_irqs(&self, request: &Triggers) -> io::Result<()>;
    /// `VFIO_DEVICE_RESET`
    fn reset(&self) -> io::Result<()>;
    /// `VFIO_DEVICE_GET_PCI_HOT_RESET_INFO`
    fn hot_reset_info(&self, answer: &mut Answer) -> io::Result<()>;
    /// `VFIO_DEVICE_PCI_HOT_RESET`
    fn hot_reset(&self, request: &PciHotReset) -> io::Result<()>;
    /// `VFIO_DEVICE_ATTACH_IOMMUFD_PT`
    fn attach(&self, request: &mut DeviceAttachIommufdPt) -> io::Result<()>;
    /// `VFIO_DEVICE_DETACH_IOMMUFD_PT`
    fn detach(&self, request: &DeviceDetachIommufdPt) -> io::Result<()>;
    /// `pread64`. The offset is one of the descriptor, not of a region.
    fn read(&self, offset: u64, to: &mut [u8]) -> io::Result<usize>;
    /// `pwrite64`, with the same kind of offset.
    fn write(&self, offset: u64, from: &[u8]) -> io::Result<usize>;
}

/// What TiVisor asks `/dev/iommu`.
pub trait IommufdCalls: fmt::Debug + Send + Sync {
    /// The descriptor, for [`DeviceCalls::bind`].
    fn descriptor(&self) -> BorrowedFd<'_>;
    /// `IOMMU_IOAS_ALLOC`
    fn create_ioas(&self, request: &mut IoasAlloc) -> io::Result<()>;
    /// `IOMMU_IOAS_ALLOW_IOVAS`
    fn allow_iovas(&self, ioas: u32, ranges: &[IovaRange]) -> io::Result<()>;
    /// `IOMMU_IOAS_MAP`
    ///
    /// # Safety
    ///
    /// The device can change the `length` bytes at `user_va`, from now until they are unmapped, and
    /// the kernel can look up their pages later. So until then, the addresses must stay mapped to
    /// the same shared memory, and this process must only use it with atomics.
    unsafe fn map(&self, request: &mut IoasMap) -> io::Result<()>;
    /// `IOMMU_IOAS_UNMAP`
    fn unmap(&self, request: &mut IoasUnmap) -> io::Result<()>;
}

/// Bytes for an answer whose length depends on the kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer(Vec<u8>);

impl Answer {
    /// Zeros, with room for the length, which is the first field.
    pub(super) fn new(len: usize) -> Self {
        Self(vec![0; len.max(4)])
    }

    /// All bytes. The kernel may not have used the last ones.
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }

    /// All bytes, to write an answer.
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }

    /// Writes how many bytes there are to the first field, as the kernel wants to know it.
    fn set_length(&mut self) {
        // The callers limit it. The kernel could only write less with this.
        let len = u32::try_from(self.0.len()).unwrap_or(u32::MAX);
        self.0[..4].copy_from_slice(&len.to_ne_bytes());
    }
}

/// Which descriptors the kernel shall write to when interrupts arrive.
#[derive(Debug)]
pub struct Triggers<'a> {
    /// The kind of interrupt.
    pub index: u32,
    /// The first vector.
    pub start: u32,
    /// One entry for each vector from there. Vectors without an eventfd do not arrive. With no
    /// entry at all, the kind is disabled.
    pub eventfds: &'a [Option<BorrowedFd<'a>>],
}

impl Triggers<'_> {
    /// `struct vfio_irq_set` with its data. All parts of it have four bytes.
    fn encode(&self) -> io::Result<Vec<u32>> {
        const HEADER: usize = size_of::<IrqSet>() / 4;
        let invalid = |_| io::Error::from(io::ErrorKind::InvalidInput);
        let words = HEADER + self.eventfds.len();
        let data = match self.eventfds {
            [] => uapi::IRQ_SET_DATA_NONE,
            _ => uapi::IRQ_SET_DATA_EVENTFD,
        };
        let mut request = Vec::with_capacity(words);
        // In the order of the fields.
        request.extend([
            u32::try_from(words * 4).map_err(invalid)?,
            data | uapi::IRQ_SET_ACTION_TRIGGER,
            self.index,
            self.start,
            u32::try_from(self.eventfds.len()).map_err(invalid)?,
        ]);
        let number = |fd: &Option<BorrowedFd>| fd.map_or(-1, |fd| fd.as_raw_fd()) as u32;
        request.extend(self.eventfds.iter().map(number));
        Ok(request)
    }
}

/// # Safety
///
/// `argument` must be what the driver of `file` expects for this operation.
unsafe fn ioctl<T>(file: &File, operation: u32, argument: *mut T) -> io::Result<()> {
    #[cfg(test)]
    tests::CALLS.with_borrow_mut(|calls| calls.push(operation));
    // SAFETY: this is the condition of this function.
    if unsafe { libc::ioctl(file.as_raw_fd(), operation as libc::Ioctl, argument) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A device of the host.
#[derive(Debug)]
pub struct KernelDevice(File);

impl KernelDevice {
    /// Uses a descriptor that the caller has opened or received. Nothing here opens a path (D-49).
    ///
    /// # Safety
    ///
    /// - It must be a file in `/dev/vfio/devices`. For another driver, the operations could mean
    ///   something else, and change other memory.
    /// - It must not be one of those named `noiommu-*`, which are in the same directory. Such a
    ///   device can change all memory of the host, and [`Region::write`](super::Region::write)
    ///   could start that.
    ///
    /// S-D2 says how to check both.
    pub unsafe fn new(file: File) -> Self {
        Self(file)
    }
}

// SAFETY of all `ioctl` below: the descriptor belongs to VFIO, because of the condition of `new`.
// The first field of each structure says how many bytes the kernel can use, or the structure has a
// fixed size, and it is borrowed until the call returns.
impl DeviceCalls for KernelDevice {
    fn bind(&self, iommufd: BorrowedFd, request: &mut DeviceBindIommufd) -> io::Result<()> {
        request.iommufd = iommufd.as_raw_fd();
        request.argsz = size_of_val(request) as u32;
        // SAFETY: see above.
        unsafe { ioctl(&self.0, uapi::DEVICE_BIND_IOMMUFD, request) }
    }

    fn info(&self, answer: &mut DeviceInfo) -> io::Result<()> {
        answer.argsz = size_of_val(answer) as u32;
        // SAFETY: see above.
        unsafe { ioctl(&self.0, uapi::DEVICE_GET_INFO, answer) }
    }

    fn region_info(&self, answer: &mut Answer) -> io::Result<()> {
        answer.set_length();
        // SAFETY: see above.
        unsafe { ioctl(&self.0, uapi::DEVICE_GET_REGION_INFO, answer.0.as_mut_ptr()) }
    }

    fn irq_info(&self, answer: &mut IrqInfo) -> io::Result<()> {
        answer.argsz = size_of_val(answer) as u32;
        // SAFETY: see above.
        unsafe { ioctl(&self.0, uapi::DEVICE_GET_IRQ_INFO, answer) }
    }

    fn set_irqs(&self, request: &Triggers) -> io::Result<()> {
        let mut request = request.encode()?;
        // SAFETY: see above. The descriptors in the data are borrowed too.
        unsafe { ioctl(&self.0, uapi::DEVICE_SET_IRQS, request.as_mut_ptr()) }
    }

    fn reset(&self) -> io::Result<()> {
        // SAFETY: see above. This one has no argument.
        unsafe { ioctl(&self.0, uapi::DEVICE_RESET, ptr::null_mut::<u8>()) }
    }

    fn hot_reset_info(&self, answer: &mut Answer) -> io::Result<()> {
        answer.set_length();
        let operation = uapi::DEVICE_GET_PCI_HOT_RESET_INFO;
        // SAFETY: see above.
        unsafe { ioctl(&self.0, operation, answer.0.as_mut_ptr()) }
    }

    fn hot_reset(&self, request: &PciHotReset) -> io::Result<()> {
        let mut request = PciHotReset {
            argsz: size_of_val(request) as u32,
            // This structure has room for none of them.
            count: 0,
            ..*request
        };
        // SAFETY: see above.
        unsafe { ioctl(&self.0, uapi::DEVICE_PCI_HOT_RESET, &raw mut request) }
    }

    fn attach(&self, request: &mut DeviceAttachIommufdPt) -> io::Result<()> {
        request.argsz = size_of_val(request) as u32;
        // SAFETY: see above.
        unsafe { ioctl(&self.0, uapi::DEVICE_ATTACH_IOMMUFD_PT, request) }
    }

    fn detach(&self, request: &DeviceDetachIommufdPt) -> io::Result<()> {
        let mut request = DeviceDetachIommufdPt {
            argsz: size_of_val(request) as u32,
            ..*request
        };
        // SAFETY: see above.
        unsafe { ioctl(&self.0, uapi::DEVICE_DETACH_IOMMUFD_PT, &raw mut request) }
    }

    fn read(&self, offset: u64, to: &mut [u8]) -> io::Result<usize> {
        self.0.read_at(to, offset)
    }

    fn write(&self, offset: u64, from: &[u8]) -> io::Result<usize> {
        self.0.write_at(from, offset)
    }
}

/// The IOMMU of the host.
#[derive(Debug)]
pub struct KernelIommufd(File);

impl KernelIommufd {
    /// Uses a descriptor that the caller has opened or received. Nothing here opens a path (D-49).
    ///
    /// # Safety
    ///
    /// It must be `/dev/iommu`. For another driver, the operations could mean something else, and
    /// change other memory.
    pub unsafe fn new(file: File) -> Self {
        Self(file)
    }
}

// SAFETY of all `ioctl` below: the descriptor belongs to iommufd, because of the condition of
// `new`. The first field of each structure is its size, and it is borrowed until the call returns.
impl IommufdCalls for KernelIommufd {
    fn descriptor(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }

    fn create_ioas(&self, request: &mut IoasAlloc) -> io::Result<()> {
        request.size = size_of_val(request) as u32;
        // SAFETY: see above.
        unsafe { ioctl(&self.0, uapi::IOAS_ALLOC, request) }
    }

    fn allow_iovas(&self, ioas: u32, ranges: &[IovaRange]) -> io::Result<()> {
        let count = u32::try_from(ranges.len());
        let mut request = IoasAllowIovas {
            size: size_of::<IoasAllowIovas>() as u32,
            ioas_id: ioas,
            num_iovas: count.map_err(|_| io::ErrorKind::InvalidInput)?,
            reserved: 0,
            allowed_iovas: ranges.as_ptr() as u64,
        };
        // SAFETY: see above. The kernel only reads the ranges, whose number is given.
        unsafe { ioctl(&self.0, uapi::IOAS_ALLOW_IOVAS, &raw mut request) }
    }

    unsafe fn map(&self, request: &mut IoasMap) -> io::Result<()> {
        request.size = size_of_val(request) as u32;
        // SAFETY: see above. The caller promises the rest for the memory.
        unsafe { ioctl(&self.0, uapi::IOAS_MAP, request) }
    }

    fn unmap(&self, request: &mut IoasUnmap) -> io::Result<()> {
        request.size = size_of_val(request) as u32;
        // SAFETY: see above.
        unsafe { ioctl(&self.0, uapi::IOAS_UNMAP, request) }
    }
}

#[cfg(test)]
mod tests;
