//! Devices of the host for one VM, through VFIO and iommufd (D-48).
//!
//! These are only the parts. Nothing uses them yet, and no real device was tried. An [`Iommu`] and
//! its [`Device`]s exist until the process ends, and a reset of the VM does not open them again
//! (D-49). The caller is responsible for the order of the steps (S-D5).
//!
//! # Interrupted system calls
//!
//! | Calls | After `EINTR` | Reason |
//! |---|---|---|
//! | Questions about the device | Again | They change nothing |
//! | `pread64`, `pwrite64` | Again | It means that no byte was transferred |
//! | All others | An error | The documentation does not say what has happened by then. A second reset could reach a device that is in use again, and a second mapping would find the first one |

pub mod answers;
pub mod calls;
#[expect(
    missing_docs,
    reason = "the fields are explained in the headers of Linux"
)]
pub mod uapi;

use std::fmt;
use std::io;
use std::ops::{Range, RangeInclusive};
use std::os::fd::BorrowedFd;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;

use answers::{HostAddress, Interrupts, Problem, RegionAnswer};
use calls::{Answer, DeviceCalls, IommufdCalls, Triggers};
use uapi::{
    DeviceAttachIommufdPt, DeviceBindIommufd, DeviceDetachIommufdPt, DeviceInfo, IoasAlloc,
    IoasMap, IoasUnmap, IovaRange, IrqInfo, PciHotReset, PciHotResetInfo, RegionInfo,
};

/// An operation has failed. The names of the operations are those of the headers of Linux.
#[derive(Debug)]
pub enum VfioError {
    /// The kernel has refused it.
    Refused {
        /// The operation.
        call: &'static str,
        /// The answer of the kernel.
        source: io::Error,
    },
    /// The kernel or the device has given an answer that cannot be right.
    WrongAnswer {
        /// The operation.
        call: &'static str,
        /// What is wrong.
        problem: &'static str,
    },
    /// The caller has asked for something impossible. Nothing was done.
    WrongRequest {
        /// The operation.
        call: &'static str,
        /// What is wrong.
        problem: &'static str,
    },
    /// The reset of the bus would affect devices that are not in this VM. Nothing was done.
    SharedReset(Vec<HostAddress>),
}

impl fmt::Display for VfioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused { call, source } => write!(f, "{call} has failed: {source}"),
            Self::WrongAnswer { call, problem } => {
                write!(f, "{call} has given a wrong answer: {problem}")
            }
            Self::WrongRequest { call, problem } => write!(f, "cannot use {call}: {problem}"),
            Self::SharedReset(others) => {
                f.write_str("the reset would also affect devices that are not in this VM:")?;
                others.iter().try_for_each(|other| write!(f, " {other}"))
            }
        }
    }
}

impl std::error::Error for VfioError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Refused { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// It is not known whether devices can still use the memory. **The caller must keep the memory**, and
/// must not give it to another VM.
#[derive(Debug)]
pub struct DmaMayContinue(pub VfioError);

impl fmt::Display for DmaMayContinue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "devices may still use the memory of the VM: {}", self.0)
    }
}

impl std::error::Error for DmaMayContinue {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

fn refused(call: &'static str) -> impl FnOnce(io::Error) -> VfioError {
    move |source| VfioError::Refused { call, source }
}

fn wrong_answer(call: &'static str) -> impl FnOnce(Problem) -> VfioError {
    move |problem| VfioError::WrongAnswer { call, problem }
}

/// Fails unless the condition is true. Nothing was done then.
fn require(is_right: bool, call: &'static str, problem: Problem) -> Result<(), VfioError> {
    match is_right {
        true => Ok(()),
        false => Err(VfioError::WrongRequest { call, problem }),
    }
}

/// Repeats a call that a signal has interrupted. Only for those where the table above allows it.
fn again<T>(mut call: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match call() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

/// The addresses that all devices of one VM can use, which are those of the guest (S-D4).
///
/// There is one for each VM (D-49), so its devices cannot get the memory of another one.
#[derive(Debug)]
pub struct Iommu {
    calls: Arc<dyn IommufdCalls>,
    /// The number of the IOAS, which exists until the last descriptor is closed.
    ioas: u32,
}

impl Iommu {
    /// Creates an IOAS that is still empty.
    pub fn new(calls: Arc<dyn IommufdCalls>) -> Result<Self, VfioError> {
        let mut request = IoasAlloc::default();
        let result = calls.create_ioas(&mut request);
        result.map_err(refused("IOMMU_IOAS_ALLOC"))?;
        let ioas = request.out_ioas_id;
        Ok(Self { calls, ioas })
    }

    /// Declares which addresses the VM needs. A device that cannot use all of them cannot be
    /// attached later.
    pub fn allow(&self, addresses: &[RangeInclusive<u64>]) -> Result<(), VfioError> {
        const CALL: &str = "IOMMU_IOAS_ALLOW_IOVAS";
        // An empty list would remove the declaration.
        let is_right = !addresses.is_empty() && addresses.iter().all(|range| !range.is_empty());
        require(is_right, CALL, "a range is empty")?;
        let ranges = addresses.iter().map(|range| IovaRange {
            start: *range.start(),
            last: *range.end(),
        });
        let ranges: Vec<_> = ranges.collect();
        let result = self.calls.allow_iovas(self.ioas, &ranges);
        result.map_err(refused(CALL))
    }

    /// Lets the attached devices read and write memory at these addresses, and pins its pages.
    ///
    /// The kernel cannot be interrupted, so the caller should divide a large RAM (D-52). If one part
    /// fails, the caller unmaps the range of all parts, with the size of those that succeeded. If
    /// none did, nothing here can show that the memory is free, so the process has to keep it.
    ///
    /// # Safety
    ///
    /// The kernel keeps the host address, and may look up its pages later, for example in
    /// [`Device::attach`]. So all of this must be true until [`Iommu::unmap`] has succeeded for the
    /// memory:
    ///
    /// - Its host addresses stay mapped to the same shared memory. The process does not unmap, move
    ///   or replace them, and removes no pages from the file.
    /// - This process only uses the memory with atomics, because a device can change it.
    ///
    /// [`Device::detach`] does not end this, and neither does a failure of this function. Only
    /// after [`VfioError::WrongRequest`], nothing has begun.
    pub unsafe fn map(&self, memory: &[AtomicU8], address: u64) -> Result<(), DmaMayContinue> {
        const CALL: &str = "IOMMU_IOAS_MAP";
        let mut request = IoasMap {
            flags: uapi::IOAS_MAP_FIXED_IOVA | uapi::IOAS_MAP_READABLE | uapi::IOAS_MAP_WRITEABLE,
            ioas_id: self.ioas,
            user_va: memory.as_ptr() as u64,
            length: memory.len() as u64,
            iova: address,
            ..IoasMap::default()
        };
        let last = request.length.checked_sub(1);
        let fits = last.is_some_and(|last| address.checked_add(last).is_some());
        // SAFETY: the conditions of this function include those of the call.
        let result = require(fits, CALL, "the range is empty or too large")
            .and_then(|()| unsafe { self.calls.map(&mut request) }.map_err(refused(CALL)));
        let is_there = request.iova == address;
        result
            .and_then(|()| match is_there {
                true => Ok(()),
                false => Err(wrong_answer(CALL)("the memory is at another address")),
            })
            .map_err(DmaMayContinue)
    }

    /// Takes all memory at these addresses from the devices. They must cover whole ranges of
    /// [`Iommu::map`], whose sizes together are `mapped`.
    ///
    /// Only after this has succeeded, the memory can be used for something else.
    pub fn unmap(&self, addresses: RangeInclusive<u64>, mapped: u64) -> Result<(), DmaMayContinue> {
        const CALL: &str = "IOMMU_IOAS_UNMAP";
        let (start, last) = addresses.into_inner();
        let mut request = IoasUnmap {
            ioas_id: self.ioas,
            iova: start,
            // All 2^64 bytes do not fit into the field. The header says that one byte less means
            // everything.
            length: last.wrapping_sub(start).saturating_add(1),
            ..IoasUnmap::default()
        };
        // The length of 0..=MAX - 1 would mean everything too.
        let is_right = start <= last && mapped > 0 && (start, last) != (0, u64::MAX - 1);
        require(is_right, CALL, "the range is empty or cannot be expressed")
            .and_then(|()| self.calls.unmap(&mut request).map_err(refused(CALL)))
            .and_then(|()| match request.length == mapped {
                true => Ok(()),
                false => Err(wrong_answer(CALL)("another number of bytes is unmapped")),
            })
            .map_err(DmaMayContinue)
    }
}

/// The kinds of interrupts of a PCI device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptKind {
    /// The one with a line. TiVisor only looks whether it is the only one of a device (S-D8).
    Intx,
    /// MSI
    Msi,
    /// MSI-X
    Msix,
    /// An error of PCI Express that the host cannot correct (S-D11).
    Error,
    /// The host wants the device back (S-D11).
    Return,
}

impl InterruptKind {
    fn index(self) -> u32 {
        match self {
            Self::Intx => uapi::PCI_INTX_IRQ_INDEX,
            Self::Msi => uapi::PCI_MSI_IRQ_INDEX,
            Self::Msix => uapi::PCI_MSIX_IRQ_INDEX,
            Self::Error => uapi::PCI_ERR_IRQ_INDEX,
            Self::Return => uapi::PCI_REQ_IRQ_INDEX,
        }
    }

    /// The largest number of vectors.
    fn limit(self) -> u32 {
        match self {
            Self::Msi => 32,
            Self::Msix => answers::MAX_VECTORS,
            Self::Intx | Self::Error | Self::Return => 1,
        }
    }
}

/// The parts of a PCI device that TiVisor uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionKind {
    /// One of the six BARs. A BAR with 64 bits uses the number of its first half.
    Bar(u8),
    /// The expansion ROM.
    Rom,
    /// The configuration space.
    Config,
}

/// A device of the host that belongs to one VM.
///
/// It exists only after `VFIO_DEVICE_BIND_IOMMUFD`, because the kernel refuses the rest before
/// that. The kernel ends the binding when the last descriptor of the device is closed.
#[derive(Debug)]
pub struct Device {
    calls: Arc<dyn DeviceCalls>,
    iommu: Arc<Iommu>,
    /// The number of the device in its iommufd.
    id: u32,
    regions: u32,
    interrupts: u32,
    can_reset: bool,
}

impl Device {
    /// Binds the device to the IOMMU of the VM. It cannot use any memory yet.
    pub fn bind(calls: Arc<dyn DeviceCalls>, iommu: &Arc<Iommu>) -> Result<Self, VfioError> {
        const CALL: &str = "VFIO_DEVICE_BIND_IOMMUFD";
        const INFO: &str = "VFIO_DEVICE_GET_INFO";
        let mut request = DeviceBindIommufd::default();
        let result = calls.bind(iommu.calls.descriptor(), &mut request);
        result.map_err(refused(CALL))?;
        let id = request.out_devid;
        // Otherwise, the answers about a reset would not show which device is this one.
        if [uapi::PCI_DEVID_OWNED, uapi::PCI_DEVID_NOT_OWNED].contains(&id) {
            return Err(wrong_answer(CALL)("this cannot be the number of a device"));
        }
        let mut info = DeviceInfo::default();
        again(|| calls.info(&mut info)).map_err(refused(INFO))?;
        let (regions, interrupts, can_reset) =
            answers::device(&info).map_err(wrong_answer(INFO))?;
        Ok(Self {
            calls,
            iommu: Arc::clone(iommu),
            id,
            regions,
            interrupts,
            can_reset,
        })
    }

    /// Whether [`Device::reset`] can work.
    pub fn can_reset(&self) -> bool {
        self.can_reset
    }

    /// Resets the device alone. This can take many seconds, and nothing can end it earlier (D-50).
    ///
    /// The success does not show that the memory of the device is empty (D-51).
    pub fn reset(&self) -> Result<(), VfioError> {
        const CALL: &str = "VFIO_DEVICE_RESET";
        require(self.can_reset, CALL, "the device does not support it")?;
        self.calls.reset().map_err(refused(CALL))
    }

    /// Finds out whether [`Device::hot_reset`] would only affect devices of this VM.
    pub fn check_hot_reset(&self) -> Result<(), VfioError> {
        const CALL: &str = "VFIO_DEVICE_GET_PCI_HOT_RESET_INFO";
        // Enough for a slot with two devices.
        let mut len = size_of::<PciHotResetInfo>() + 16 * size_of::<uapi::PciDependentDevice>();
        let answer = loop {
            let mut answer = Answer::new(len);
            match again(|| self.calls.hot_reset_info(&mut answer)) {
                Ok(()) => break answer,
                // The header does not say that the answer has the right length then.
                Err(e) if e.raw_os_error() == Some(libc::ENOSPC) && len < answers::MAX_ANSWER => {
                    len = (len * 4).min(answers::MAX_ANSWER);
                }
                Err(e) => return Err(refused(CALL)(e)),
            }
        };
        let others = answers::others_in_hot_reset(answer.bytes(), self.id);
        match others.map_err(wrong_answer(CALL))? {
            others if others.is_empty() => Ok(()),
            others => Err(VfioError::SharedReset(others)),
        }
    }

    /// Resets the bus or the slot of the device, if that only affects devices of this VM (D-51).
    ///
    /// All of these lose their state. Otherwise, this is like [`Device::reset`].
    pub fn hot_reset(&self) -> Result<(), VfioError> {
        self.check_hot_reset()?;
        let result = self.calls.hot_reset(&PciHotReset::default());
        result.map_err(refused("VFIO_DEVICE_PCI_HOT_RESET"))
    }

    /// Lets the device use the memory that is mapped in the IOMMU of the VM, now and later.
    ///
    /// It may be attached even if this fails.
    pub fn attach(&self) -> Result<(), VfioError> {
        let mut request = DeviceAttachIommufdPt {
            pt_id: self.iommu.ioas,
            ..DeviceAttachIommufdPt::default()
        };
        let result = self.calls.attach(&mut request);
        result.map_err(refused("VFIO_DEVICE_ATTACH_IOMMUFD_PT"))
    }

    /// Takes all memory from the device. After success, the kernel blocks its accesses.
    pub fn detach(&self) -> Result<(), DmaMayContinue> {
        let result = self.calls.detach(&DeviceDetachIommufdPt::default());
        result
            .map_err(refused("VFIO_DEVICE_DETACH_IOMMUFD_PT"))
            .map_err(DmaMayContinue)
    }

    /// Asks for the size and the place of a region. One that the device does not have is empty.
    pub fn region(&self, kind: RegionKind) -> Result<Region, VfioError> {
        const CALL: &str = "VFIO_DEVICE_GET_REGION_INFO";
        let index = match kind {
            RegionKind::Bar(bar) => {
                require(bar < 6, CALL, "there are only six BARs")?;
                uapi::PCI_BAR0_REGION_INDEX + u32::from(bar)
            }
            RegionKind::Rom => uapi::PCI_ROM_REGION_INDEX,
            RegionKind::Config => uapi::PCI_CONFIG_REGION_INDEX,
        };
        let found = |info| Region {
            calls: Arc::clone(&self.calls),
            info,
        };
        if index >= self.regions {
            return Ok(found(answers::Region::default()));
        }
        let mut len = 256;
        // The length can only change if the kernel gives another answer each time.
        for _ in 0..4 {
            let mut answer = Answer::new(len);
            let place = std::mem::offset_of!(RegionInfo, index);
            answer.bytes_mut()[place..place + 4].copy_from_slice(&index.to_ne_bytes());
            again(|| self.calls.region_info(&mut answer)).map_err(refused(CALL))?;
            match answers::region(answer.bytes(), index).map_err(wrong_answer(CALL))? {
                RegionAnswer::Complete(info) => return Ok(found(info)),
                RegionAnswer::NeedsMore(needed) => len = needed,
            }
        }
        Err(wrong_answer(CALL)("its length changes each time"))
    }

    /// Asks how many interrupts of a kind the device has.
    pub fn interrupts(&self, kind: InterruptKind) -> Result<Interrupts, VfioError> {
        const CALL: &str = "VFIO_DEVICE_GET_IRQ_INFO";
        let index = kind.index();
        if index >= self.interrupts {
            return Ok(Interrupts::default());
        }
        let mut info = IrqInfo {
            index,
            ..IrqInfo::default()
        };
        again(|| self.calls.irq_info(&mut info)).map_err(refused(CALL))?;
        answers::interrupts(&info, index, kind.limit()).map_err(wrong_answer(CALL))
    }

    /// Sends the vectors from `start` to these eventfds, and drops those without one. The first
    /// call enables the kind.
    pub fn enable_interrupts(
        &self,
        kind: InterruptKind,
        start: u32,
        eventfds: &[Option<BorrowedFd>],
    ) -> Result<(), VfioError> {
        const CALL: &str = "VFIO_DEVICE_SET_IRQS";
        // It would arrive once and then stay masked, because nothing here unmasks it (D-54).
        let is_message = kind != InterruptKind::Intx;
        require(is_message, CALL, "INTx is not supported")?;
        // Without a vector, this would disable the kind.
        require(!eventfds.is_empty(), CALL, "there is no vector")?;
        let count = u32::try_from(eventfds.len()).ok();
        let end = count.and_then(|count| start.checked_add(count));
        let fits = end.is_some_and(|end| end <= kind.limit());
        require(fits, CALL, "there cannot be so many vectors")?;
        self.set_interrupts(&Triggers {
            index: kind.index(),
            start,
            eventfds,
        })
    }

    /// Disables all vectors of a kind.
    pub fn disable_interrupts(&self, kind: InterruptKind) -> Result<(), VfioError> {
        self.set_interrupts(&Triggers {
            index: kind.index(),
            start: 0,
            eventfds: &[],
        })
    }

    fn set_interrupts(&self, request: &Triggers) -> Result<(), VfioError> {
        let result = self.calls.set_irqs(request);
        result.map_err(refused("VFIO_DEVICE_SET_IRQS"))
    }
}

/// A part of a [`Device`], which stays open with it.
#[derive(Debug, Clone)]
pub struct Region {
    calls: Arc<dyn DeviceCalls>,
    info: answers::Region,
}

impl Region {
    /// The number of bytes, or 0 if the device does not have this region.
    pub fn size(&self) -> u64 {
        self.info.size
    }

    /// The parts that the kernel lets a process map, in their order and without overlaps. They
    /// consist of whole pages, because mapping a part of a page would show the rest too. They can
    /// contain the table of MSI-X, which TiVisor must not give to the guest (S-D7).
    pub fn mappable(&self) -> &[Range<u64>] {
        &self.info.mappable
    }

    /// The offset in the descriptor, if the bytes are inside. Those of another region would follow.
    fn place(&self, offset: u64, len: usize, call: &'static str) -> Result<u64, VfioError> {
        let end = offset.checked_add(len as u64);
        let is_inside = len > 0 && end.is_some_and(|end| end <= self.info.size);
        require(is_inside, call, "this is outside of the region")?;
        // The answer was checked, so the end of the region is a valid offset too.
        Ok(self.info.offset + offset)
    }

    /// Reads from the device. For a register, `to` has to be as long as the register.
    pub fn read(&self, offset: u64, to: &mut [u8]) -> Result<(), VfioError> {
        const CALL: &str = "pread64";
        let place = self.place(offset, to.len(), CALL)?;
        let count = again(|| self.calls.read(place, to)).map_err(refused(CALL))?;
        is_complete(count == to.len(), CALL)
    }

    /// Writes to the device. For a register, `from` has to be as long as the register.
    pub fn write(&self, offset: u64, from: &[u8]) -> Result<(), VfioError> {
        const CALL: &str = "pwrite64";
        let place = self.place(offset, from.len(), CALL)?;
        let count = again(|| self.calls.write(place, from)).map_err(refused(CALL))?;
        is_complete(count == from.len(), CALL)
    }
}

/// A second call for the rest would be another access to the device.
fn is_complete(is_complete: bool, call: &'static str) -> Result<(), VfioError> {
    match is_complete {
        true => Ok(()),
        false => Err(wrong_answer(call)("only a part was transferred")),
    }
}

#[cfg(test)]
mod tests;
