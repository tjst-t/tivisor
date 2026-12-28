//! The structures and numbers of `linux/vfio.h` and `linux/iommufd.h` that TiVisor uses (D-48).
//!
//! Only the way with one file per device is here, not the older one with groups. The names are those
//! of the headers in the style of Rust.

/// `VFIO_TYPE` and `IOMMUFD_TYPE`, the same character for both.
const TYPE: u32 = b';' as u32;

/// The number of an operation of `ioctl`. All of these use `_IO`, which has no size and no direction.
const fn operation(number: u32) -> u32 {
    TYPE << 8 | number
}

/// `VFIO_BASE`
const VFIO: u32 = 100;

/// `VFIO_DEVICE_GET_INFO`
pub const DEVICE_GET_INFO: u32 = operation(VFIO + 7);
/// `VFIO_DEVICE_GET_REGION_INFO`
pub const DEVICE_GET_REGION_INFO: u32 = operation(VFIO + 8);
/// `VFIO_DEVICE_GET_IRQ_INFO`
pub const DEVICE_GET_IRQ_INFO: u32 = operation(VFIO + 9);
/// `VFIO_DEVICE_SET_IRQS`
pub const DEVICE_SET_IRQS: u32 = operation(VFIO + 10);
/// `VFIO_DEVICE_RESET`
pub const DEVICE_RESET: u32 = operation(VFIO + 11);
/// `VFIO_DEVICE_GET_PCI_HOT_RESET_INFO`
pub const DEVICE_GET_PCI_HOT_RESET_INFO: u32 = operation(VFIO + 12);
/// `VFIO_DEVICE_PCI_HOT_RESET`
pub const DEVICE_PCI_HOT_RESET: u32 = operation(VFIO + 13);
/// `VFIO_DEVICE_BIND_IOMMUFD`
pub const DEVICE_BIND_IOMMUFD: u32 = operation(VFIO + 18);
/// `VFIO_DEVICE_ATTACH_IOMMUFD_PT`
pub const DEVICE_ATTACH_IOMMUFD_PT: u32 = operation(VFIO + 19);
/// `VFIO_DEVICE_DETACH_IOMMUFD_PT`
pub const DEVICE_DETACH_IOMMUFD_PT: u32 = operation(VFIO + 20);

/// `IOMMU_IOAS_ALLOC`
pub const IOAS_ALLOC: u32 = operation(0x81);
/// `IOMMU_IOAS_ALLOW_IOVAS`
pub const IOAS_ALLOW_IOVAS: u32 = operation(0x82);
/// `IOMMU_IOAS_MAP`
pub const IOAS_MAP: u32 = operation(0x85);
/// `IOMMU_IOAS_UNMAP`
pub const IOAS_UNMAP: u32 = operation(0x86);

/// `struct vfio_device_info`
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    pub argsz: u32,
    pub flags: u32,
    pub num_regions: u32,
    pub num_irqs: u32,
    pub cap_offset: u32,
    pub pad: u32,
}

/// `VFIO_DEVICE_FLAGS_RESET`
pub const DEVICE_FLAGS_RESET: u32 = 1 << 0;
/// `VFIO_DEVICE_FLAGS_PCI`
pub const DEVICE_FLAGS_PCI: u32 = 1 << 1;

/// `struct vfio_region_info`. Capabilities can follow it.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RegionInfo {
    pub argsz: u32,
    pub flags: u32,
    pub index: u32,
    pub cap_offset: u32,
    pub size: u64,
    pub offset: u64,
}

/// `VFIO_REGION_INFO_FLAG_READ`
pub const REGION_INFO_FLAG_READ: u32 = 1 << 0;
/// `VFIO_REGION_INFO_FLAG_WRITE`
pub const REGION_INFO_FLAG_WRITE: u32 = 1 << 1;
/// `VFIO_REGION_INFO_FLAG_MMAP`
pub const REGION_INFO_FLAG_MMAP: u32 = 1 << 2;
/// `VFIO_REGION_INFO_FLAG_CAPS`
pub const REGION_INFO_FLAG_CAPS: u32 = 1 << 3;

/// `struct vfio_info_cap_header`
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InfoCapHeader {
    pub id: u16,
    pub version: u16,
    pub next: u32,
}

/// `VFIO_REGION_INFO_CAP_SPARSE_MMAP`
pub const REGION_INFO_CAP_SPARSE_MMAP: u16 = 1;

/// `struct vfio_region_info_cap_sparse_mmap`. The areas follow it.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RegionInfoCapSparseMmap {
    pub header: InfoCapHeader,
    pub nr_areas: u32,
    pub reserved: u32,
}

/// `struct vfio_region_sparse_mmap_area`
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RegionSparseMmapArea {
    pub offset: u64,
    pub size: u64,
}

/// `struct vfio_irq_info`
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IrqInfo {
    pub argsz: u32,
    pub flags: u32,
    pub index: u32,
    pub count: u32,
}

/// `VFIO_IRQ_INFO_EVENTFD`
pub const IRQ_INFO_EVENTFD: u32 = 1 << 0;
/// `VFIO_IRQ_INFO_NORESIZE`
pub const IRQ_INFO_NORESIZE: u32 = 1 << 3;

/// `struct vfio_irq_set`. The data follows it.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IrqSet {
    pub argsz: u32,
    pub flags: u32,
    pub index: u32,
    pub start: u32,
    pub count: u32,
}

/// `VFIO_IRQ_SET_DATA_NONE`
pub const IRQ_SET_DATA_NONE: u32 = 1 << 0;
/// `VFIO_IRQ_SET_DATA_EVENTFD`
pub const IRQ_SET_DATA_EVENTFD: u32 = 1 << 2;
/// `VFIO_IRQ_SET_ACTION_TRIGGER`
pub const IRQ_SET_ACTION_TRIGGER: u32 = 1 << 5;

/// `VFIO_PCI_BAR0_REGION_INDEX`. The other BARs follow.
pub const PCI_BAR0_REGION_INDEX: u32 = 0;
/// `VFIO_PCI_ROM_REGION_INDEX`
pub const PCI_ROM_REGION_INDEX: u32 = 6;
/// `VFIO_PCI_CONFIG_REGION_INDEX`
pub const PCI_CONFIG_REGION_INDEX: u32 = 7;

/// `VFIO_PCI_INTX_IRQ_INDEX`
pub const PCI_INTX_IRQ_INDEX: u32 = 0;
/// `VFIO_PCI_MSI_IRQ_INDEX`
pub const PCI_MSI_IRQ_INDEX: u32 = 1;
/// `VFIO_PCI_MSIX_IRQ_INDEX`
pub const PCI_MSIX_IRQ_INDEX: u32 = 2;
/// `VFIO_PCI_ERR_IRQ_INDEX`
pub const PCI_ERR_IRQ_INDEX: u32 = 3;
/// `VFIO_PCI_REQ_IRQ_INDEX`
pub const PCI_REQ_IRQ_INDEX: u32 = 4;

/// `struct vfio_pci_hot_reset_info`. The devices follow it.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PciHotResetInfo {
    pub argsz: u32,
    pub flags: u32,
    pub count: u32,
}

/// `VFIO_PCI_HOT_RESET_FLAG_DEV_ID`
pub const PCI_HOT_RESET_FLAG_DEV_ID: u32 = 1 << 0;
/// `VFIO_PCI_HOT_RESET_FLAG_DEV_ID_OWNED`
pub const PCI_HOT_RESET_FLAG_DEV_ID_OWNED: u32 = 1 << 1;

/// `struct vfio_pci_dependent_device`
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PciDependentDevice {
    pub devid: u32,
    pub segment: u16,
    pub bus: u8,
    pub devfn: u8,
}

/// `VFIO_PCI_DEVID_OWNED`
pub const PCI_DEVID_OWNED: u32 = 0;
/// `VFIO_PCI_DEVID_NOT_OWNED`, which is -1 in the header.
pub const PCI_DEVID_NOT_OWNED: u32 = u32::MAX;

/// `struct vfio_pci_hot_reset`. The descriptors of groups would follow it, but there are none here.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PciHotReset {
    pub argsz: u32,
    pub flags: u32,
    pub count: u32,
}

/// `struct vfio_device_bind_iommufd`
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeviceBindIommufd {
    pub argsz: u32,
    pub flags: u32,
    pub iommufd: i32,
    pub out_devid: u32,
}

/// `struct vfio_device_attach_iommufd_pt`
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeviceAttachIommufdPt {
    pub argsz: u32,
    pub flags: u32,
    pub pt_id: u32,
}

/// `struct vfio_device_detach_iommufd_pt`
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeviceDetachIommufdPt {
    pub argsz: u32,
    pub flags: u32,
}

/// `struct iommu_ioas_alloc`
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IoasAlloc {
    pub size: u32,
    pub flags: u32,
    pub out_ioas_id: u32,
}

/// `struct iommu_ioas_allow_iovas`
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IoasAllowIovas {
    pub size: u32,
    pub ioas_id: u32,
    pub num_iovas: u32,
    pub reserved: u32,
    pub allowed_iovas: u64,
}

/// `struct iommu_iova_range`
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IovaRange {
    pub start: u64,
    pub last: u64,
}

/// `struct iommu_ioas_map`
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IoasMap {
    pub size: u32,
    pub flags: u32,
    pub ioas_id: u32,
    pub reserved: u32,
    pub user_va: u64,
    pub length: u64,
    pub iova: u64,
}

/// `IOMMU_IOAS_MAP_FIXED_IOVA`
pub const IOAS_MAP_FIXED_IOVA: u32 = 1 << 0;
/// `IOMMU_IOAS_MAP_WRITEABLE`
pub const IOAS_MAP_WRITEABLE: u32 = 1 << 1;
/// `IOMMU_IOAS_MAP_READABLE`
pub const IOAS_MAP_READABLE: u32 = 1 << 2;

/// `struct iommu_ioas_unmap`
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IoasUnmap {
    pub size: u32,
    pub ioas_id: u32,
    pub iova: u64,
    pub length: u64,
}

#[cfg(test)]
mod tests;
