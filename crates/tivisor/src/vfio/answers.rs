//! Checks the answers of the kernel.
//!
//! The kernel is trusted, but parts of these numbers come from the device, and a driver can have a
//! defect. A wrong number must become an error here, and not a wrong address later. Nothing here
//! needs `unsafe`.

use std::fmt;
use std::mem::offset_of;
use std::ops::Range;

use super::uapi::{
    self, DeviceInfo, InfoCapHeader, IrqInfo, PciDependentDevice, PciHotResetInfo, RegionInfo,
    RegionInfoCapSparseMmap, RegionSparseMmapArea,
};

/// The most bytes that an answer can have. There is room for 4,000 areas of a region or 8,000
/// devices, which is much more than hosts have.
pub(super) const MAX_ANSWER: usize = 0x1_0000;

/// The largest number of vectors, which only MSI-X can have.
pub(super) const MAX_VECTORS: u32 = 2048;

/// The kernel would not map less than a page.
const PAGE: u64 = 0x1000;

/// What is wrong with an answer.
pub(super) type Problem = &'static str;

/// Fails unless the condition is true.
fn check(is_right: bool, problem: Problem) -> Result<(), Problem> {
    if is_right { Ok(()) } else { Err(problem) }
}

fn field<const N: usize>(bytes: &[u8], offset: usize) -> Option<[u8; N]> {
    bytes.get(offset..)?.first_chunk().copied()
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    field(bytes, offset).map(u16::from_ne_bytes)
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    field(bytes, offset).map(u32::from_ne_bytes)
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    field(bytes, offset).map(u64::from_ne_bytes)
}

/// The numbers of regions and kinds of interrupts, and whether there is a reset.
pub(super) fn device(info: &DeviceInfo) -> Result<(u32, u32, bool), Problem> {
    let is_pci = info.flags & uapi::DEVICE_FLAGS_PCI != 0;
    check(is_pci, "this is not a PCI device")?;
    let can_reset = info.flags & uapi::DEVICE_FLAGS_RESET != 0;
    Ok((info.num_regions, info.num_irqs, can_reset))
}

/// A part of the device that is accessed through its descriptor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Region {
    pub(super) size: u64,
    /// Where it begins in the descriptor.
    pub(super) offset: u64,
    /// See [`super::Region::mappable`].
    pub(super) mappable: Vec<Range<u64>>,
}

/// An answer about a region.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RegionAnswer {
    Complete(Region),
    /// The capabilities need this many bytes.
    NeedsMore(usize),
}

/// Reads an answer about the region `index`.
pub(super) fn region(bytes: &[u8], index: u32) -> Result<RegionAnswer, Problem> {
    let header = || {
        Some(RegionInfo {
            argsz: read_u32(bytes, offset_of!(RegionInfo, argsz))?,
            flags: read_u32(bytes, offset_of!(RegionInfo, flags))?,
            index: read_u32(bytes, offset_of!(RegionInfo, index))?,
            cap_offset: read_u32(bytes, offset_of!(RegionInfo, cap_offset))?,
            size: read_u64(bytes, offset_of!(RegionInfo, size))?,
            offset: read_u64(bytes, offset_of!(RegionInfo, offset))?,
        })
    };
    let info = header().ok_or("it is too short")?;
    check(info.index == index, "it is about another region")?;
    let needed = info.argsz as usize;
    check(needed >= size_of::<RegionInfo>(), "its length is too small")?;
    check(needed <= MAX_ANSWER, "its length is too large")?;
    let Some(bytes) = bytes.get(..needed) else {
        return Ok(RegionAnswer::NeedsMore(needed));
    };
    if info.size == 0 {
        // The device does not have it, so its offset means nothing.
        return Ok(RegionAnswer::Complete(Region::default()));
    }
    // Offsets of files are signed.
    let end = info.offset.checked_add(info.size);
    let fits = end.is_some_and(|end| end <= i64::MAX as u64);
    check(fits, "the region is outside of the file")?;

    let has_capabilities = info.flags & uapi::REGION_INFO_FLAG_CAPS != 0;
    let can_map = info.flags & uapi::REGION_INFO_FLAG_MMAP != 0;
    // The kernel answers so if it could not tell them. They could forbid to map some parts.
    let is_known = !(can_map && has_capabilities && info.cap_offset == 0);
    check(is_known, "the capabilities are missing")?;
    let sparse = match has_capabilities {
        true => sparse_areas(bytes, info.cap_offset, info.size)?,
        false => None,
    };
    let mut mappable = match (can_map, sparse) {
        (false, _) => Vec::new(),
        (true, Some(areas)) => areas,
        (true, None) => std::iter::once(0..info.size).collect(),
    };
    for area in &mut mappable {
        area.end -= area.end % PAGE;
    }
    mappable.retain(|area| !area.is_empty());
    Ok(RegionAnswer::Complete(Region {
        size: info.size,
        offset: info.offset,
        mappable,
    }))
}

/// Follows the list of capabilities. Returns the areas that can be mapped, if one of them limits
/// that.
fn sparse_areas(bytes: &[u8], first: u32, size: u64) -> Result<Option<Vec<Range<u64>>>, Problem> {
    const HEADER: usize = size_of::<InfoCapHeader>();
    let mut areas = None;
    let mut next = first as usize;
    // Without overlaps, there cannot be more. So a list with a loop ends here too.
    for _ in 0..bytes.len() / HEADER {
        if next == 0 {
            return Ok(areas);
        }
        let is_after = next >= size_of::<RegionInfo>();
        check(is_after, "a capability is inside of the fixed part")?;
        let header = || {
            Some(InfoCapHeader {
                id: read_u16(bytes, next + offset_of!(InfoCapHeader, id))?,
                version: read_u16(bytes, next + offset_of!(InfoCapHeader, version))?,
                next: read_u32(bytes, next + offset_of!(InfoCapHeader, next))?,
            })
        };
        let header = header().ok_or("a capability is outside of the answer")?;
        // The others do not change what may be mapped. That the table of MSI-X can be mapped too
        // does not matter, because TiVisor never does that (D-53).
        if header.id == uapi::REGION_INFO_CAP_SPARSE_MMAP {
            check(header.version == 1, "the list of areas has a new version")?;
            check(areas.is_none(), "there are two lists of areas")?;
            areas = Some(read_areas(bytes, next, size)?);
        }
        next = header.next as usize;
    }
    // The last one of the most possible capabilities.
    check(next == 0, "the list of capabilities has a loop")?;
    Ok(areas)
}

/// Reads the areas of the capability at `start`, sorted and without empty ones.
fn read_areas(bytes: &[u8], start: usize, size: u64) -> Result<Vec<Range<u64>>, Problem> {
    const AREA: usize = size_of::<RegionSparseMmapArea>();
    const OUTSIDE: Problem = "the list of areas is longer than the answer";
    let count = read_u32(bytes, start + offset_of!(RegionInfoCapSparseMmap, nr_areas));
    let list = bytes.get(start + size_of::<RegionInfoCapSparseMmap>()..);
    let (count, list) = count.zip(list).ok_or(OUTSIDE)?;
    check(count as usize <= list.len() / AREA, OUTSIDE)?;
    let mut areas = Vec::new();
    for area in list.as_chunks::<AREA>().0.iter().take(count as usize) {
        let offset = read_u64(area, offset_of!(RegionSparseMmapArea, offset));
        let len = read_u64(area, offset_of!(RegionSparseMmapArea, size));
        let (offset, len) = offset.zip(len).ok_or(OUTSIDE)?;
        if len == 0 {
            continue;
        }
        let end = offset.checked_add(len).filter(|&end| end <= size);
        let end = end.ok_or("an area is outside of the region")?;
        let is_aligned = offset.is_multiple_of(PAGE);
        check(is_aligned, "an area does not begin at a page")?;
        areas.push(offset..end);
    }
    areas.sort_unstable_by_key(|area| area.start);
    let is_separate = areas.windows(2).all(|pair| pair[0].end <= pair[1].start);
    check(is_separate, "two areas overlap")?;
    Ok(areas)
}

/// What the kernel says about a kind of interrupt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Interrupts {
    /// The number of vectors, or 0 if the device does not have this kind.
    pub count: u32,
    /// All vectors must be enabled at once (`NORESIZE`).
    pub is_fixed: bool,
}

/// Reads an answer about the interrupts `index`, of which there can be `limit`. INTx does not have
/// to work with an eventfd, because TiVisor only needs to know whether there is one.
pub(super) fn interrupts(info: &IrqInfo, index: u32, limit: u32) -> Result<Interrupts, Problem> {
    check(info.index == index, "it is about another kind of interrupt")?;
    if info.count == 0 {
        return Ok(Interrupts::default());
    }
    check(info.count <= limit, "there are too many vectors")?;
    let is_intx = index == uapi::PCI_INTX_IRQ_INDEX;
    let has_eventfd = info.flags & uapi::IRQ_INFO_EVENTFD != 0;
    check(
        is_intx || has_eventfd,
        "the interrupts cannot use an eventfd",
    )?;
    Ok(Interrupts {
        count: info.count,
        is_fixed: info.flags & uapi::IRQ_INFO_NORESIZE != 0,
    })
}

/// The place of a device in the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostAddress {
    segment: u16,
    bus: u8,
    devfn: u8,
}

impl fmt::Display for HostAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (segment, bus) = (self.segment, self.bus);
        let (device, function) = (self.devfn >> 3, self.devfn & 7);
        write!(f, "{segment:04x}:{bus:02x}:{device:02x}.{function}")
    }
}

/// Reads which devices the reset of a bus affects. Returns those that do not belong to this VM.
///
/// The kernel also accepts a device of the same IOMMU group that nobody has opened. TiVisor does
/// not, because somebody could plan to use it (D-51). `own` is the number of the asked device. The
/// others have a number only if they are bound to the same iommufd, which belongs to one VM.
pub(super) fn others_in_hot_reset(bytes: &[u8], own: u32) -> Result<Vec<HostAddress>, Problem> {
    const DEVICE: usize = size_of::<PciDependentDevice>();
    let header = || {
        Some(PciHotResetInfo {
            argsz: read_u32(bytes, offset_of!(PciHotResetInfo, argsz))?,
            flags: read_u32(bytes, offset_of!(PciHotResetInfo, flags))?,
            count: read_u32(bytes, offset_of!(PciHotResetInfo, count))?,
        })
    };
    let list = bytes.get(size_of::<PciHotResetInfo>()..);
    let (info, list) = header().zip(list).ok_or("it is too short")?;
    // Otherwise, the numbers are those of groups.
    let has_ids = info.flags & uapi::PCI_HOT_RESET_FLAG_DEV_ID != 0;
    check(has_ids, "it does not have the numbers of the devices")?;
    let count = info.count as usize;
    let fits = count <= list.len() / DEVICE;
    check(fits, "the list of devices is longer than the answer")?;
    let mut others = Vec::new();
    let mut has_own = false;
    for device in list.as_chunks::<DEVICE>().0.iter().take(count) {
        let read = || {
            Some(PciDependentDevice {
                devid: read_u32(device, offset_of!(PciDependentDevice, devid))?,
                segment: read_u16(device, offset_of!(PciDependentDevice, segment))?,
                bus: *device.get(offset_of!(PciDependentDevice, bus))?,
                devfn: *device.get(offset_of!(PciDependentDevice, devfn))?,
            })
        };
        let device = read().ok_or("it is too short")?;
        has_own |= device.devid == own;
        if [uapi::PCI_DEVID_OWNED, uapi::PCI_DEVID_NOT_OWNED].contains(&device.devid) {
            others.push(HostAddress {
                segment: device.segment,
                bus: device.bus,
                devfn: device.devfn,
            });
        }
    }
    check(has_own, "the device itself is missing")?;
    // With every device in this VM, the kernel has to agree.
    let is_owned = info.flags & uapi::PCI_HOT_RESET_FLAG_DEV_ID_OWNED != 0;
    let agrees = is_owned || !others.is_empty();
    check(agrees, "the kernel does not allow the reset")?;
    Ok(others)
}

#[cfg(test)]
mod tests;
