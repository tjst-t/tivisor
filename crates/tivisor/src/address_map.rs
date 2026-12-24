//! Layout of the guest physical address space (S-M1, D-4).
//!
//! An [`AddressMap`] is built once from a list of declared regions and does not
//! change while the VM exists (S-G5). Devices are placed inside its regions by
//! [`crate::bus::BusEditor`].

use std::fmt;

use crate::range_map::{AddressRange, RangeError, RangeMap};

pub(crate) const PAGE_SIZE: u64 = 0x1000;
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
const TIB: u64 = 1 << 40;

/// End of the largest physical address space that x86-64 defines.
const PHYSICAL_ADDRESS_LIMIT: u64 = 1 << 52;

/// Identity map page and TSS region.
///
/// KVM uses them on Intel hosts without unrestricted guest mode. They are always
/// reserved, right after the MSI address range and before the UEFI variable device
/// (0xFEF10000).
pub(crate) const IDENTITY_MAP: AddressRange = AddressRange::constant(0xfef0_0000, PAGE_SIZE);
pub(crate) const TSS: AddressRange = AddressRange::constant(0xfef0_1000, 3 * PAGE_SIZE);

/// IOAPIC registers.
pub(crate) const IOAPIC: AddressRange = AddressRange::constant(0xfec0_0000, PAGE_SIZE);

/// LAPIC registers and the addresses of MSIs.
pub(crate) const LAPIC: AddressRange = AddressRange::constant(0xfee0_0000, MIB);

/// Regions that no layout can use for anything else.
const FIXED_REGIONS: [Region; 4] = [
    Region {
        range: LAPIC,
        kind: RegionKind::LocalApic,
    },
    Region {
        range: IDENTITY_MAP,
        kind: RegionKind::IdentityMap,
    },
    Region {
        range: TSS,
        kind: RegionKind::Tss,
    },
    Region {
        range: AMD_IOMMU_HOLE,
        kind: RegionKind::HostReserved,
    },
];

/// The AMD IOMMU refuses DMA mappings here, so guests with assigned devices could
/// not use RAM or BARs in this range.
const AMD_IOMMU_HOLE: AddressRange = AddressRange::constant(0xfd_0000_0000, 12 * GIB);

const HIGH_RAM_START: u64 = 4 * GIB;
/// End of low RAM for UEFI and direct boot (D-13, D-17).
const LOW_RAM_END: u64 = 3 * GIB;

/// PCI configuration space (MMCONFIG) for UEFI and direct boot. It has room for all 256
/// buses.
pub(crate) const PCI_CONFIG: AddressRange = AddressRange::constant(0xe000_0000, 256 * MIB);

/// What a region is used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionKind {
    /// RAM for general use by the guest.
    Ram,
    /// RAM between 640 KiB and 1 MiB. It holds tables for the guest, so memory maps
    /// must not report it as usable.
    LegacyRam,
    /// 32-bit PCI BARs. Memory maps must not report it as reserved (S-M2).
    PciWindow,
    /// PCI configuration space (MMCONFIG).
    PciConfig,
    /// IOAPIC registers.
    IoApic,
    /// TPM registers and the pages reserved for its PPI.
    Tpm,
    /// LAPIC registers and the addresses of MSIs.
    LocalApic,
    /// Identity map page of KVM.
    IdentityMap,
    /// TSS region of KVM.
    Tss,
    /// Addresses that hosts with an AMD IOMMU cannot use.
    HostReserved,
}

impl RegionKind {
    /// Whether a memslot backs the region.
    fn is_ram(self) -> bool {
        matches!(self, Self::Ram | Self::LegacyRam)
    }

    /// Whether devices of the VMM can be placed in the region.
    fn holds_devices(self) -> bool {
        match self {
            Self::PciWindow | Self::PciConfig | Self::IoApic | Self::Tpm => true,
            Self::Ram
            | Self::LegacyRam
            | Self::LocalApic
            | Self::IdentityMap
            | Self::Tss
            | Self::HostReserved => false,
        }
    }
}

/// A range and its use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    /// Guest physical addresses.
    pub range: AddressRange,
    /// What they are used for.
    pub kind: RegionKind,
}

/// Why a layout cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutError {
    /// A region is invalid or overlaps another one.
    Range(RangeError),
    /// The RAM size is not a multiple of the page size or not larger than 1 MiB.
    RamSize(u64),
}

impl From<RangeError> for LayoutError {
    fn from(e: RangeError) -> Self {
        Self::Range(e)
    }
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Range(e) => write!(f, "invalid address layout: {e}"),
            Self::RamSize(size) => write!(
                f,
                "RAM size {size:#x} is not a multiple of 4 KiB larger than 1 MiB"
            ),
        }
    }
}

impl std::error::Error for LayoutError {}

/// The regions of a VM, sorted by address and free of overlaps.
#[derive(Debug, Clone)]
pub struct AddressMap(RangeMap<RegionKind>);

impl AddressMap {
    /// Builds a map from page-aligned regions.
    ///
    /// The regions that every VM must reserve ([`RegionKind::LocalApic`],
    /// [`RegionKind::IdentityMap`], [`RegionKind::Tss`] and
    /// [`RegionKind::HostReserved`]) are added automatically.
    pub fn new(regions: impl IntoIterator<Item = Region>) -> Result<Self, LayoutError> {
        let mut map = RangeMap::new();
        for Region { range, kind } in FIXED_REGIONS.into_iter().chain(regions) {
            if !range.start().is_multiple_of(PAGE_SIZE) || !range.len().is_multiple_of(PAGE_SIZE) {
                return Err(RangeError::Unaligned(range).into());
            }
            if range.end() > PHYSICAL_ADDRESS_LIMIT {
                return Err(RangeError::TooHigh(range).into());
            }
            map.insert(range, kind)?;
        }
        Ok(Self(map))
    }

    /// The layout for direct boot of Linux with `ram_size` bytes of RAM.
    ///
    /// RAM that does not fit below 3 GiB continues at 4 GiB, and after the AMD IOMMU
    /// hole at 1 TiB.
    pub fn direct_boot(ram_size: u64) -> Result<Self, LayoutError> {
        if ram_size <= MIB || !ram_size.is_multiple_of(PAGE_SIZE) {
            return Err(LayoutError::RamSize(ram_size));
        }
        let low = ram_size.min(LOW_RAM_END);
        let below_hole = (ram_size - low).min(AMD_IOMMU_HOLE.start() - HIGH_RAM_START);
        let above_hole = ram_size - low - below_hole;

        let mut regions = Vec::new();
        for (start, len, kind) in [
            (0, 640 << 10, RegionKind::Ram),
            (640 << 10, 384 << 10, RegionKind::LegacyRam),
            (MIB, low - MIB, RegionKind::Ram),
            (
                LOW_RAM_END,
                PCI_CONFIG.start() - LOW_RAM_END,
                RegionKind::PciWindow,
            ),
            (PCI_CONFIG.start(), PCI_CONFIG.len(), RegionKind::PciConfig),
            (IOAPIC.start(), IOAPIC.len(), RegionKind::IoApic),
            (0xfed4_0000, 6 * PAGE_SIZE, RegionKind::Tpm),
            (HIGH_RAM_START, below_hole, RegionKind::Ram),
            (TIB, above_hole, RegionKind::Ram),
        ] {
            if len > 0 {
                let range = AddressRange::new(start, len)?;
                regions.push(Region { range, kind });
            }
        }
        Self::new(regions)
    }

    /// All regions in the order of their addresses.
    ///
    /// Addresses in no region have neither RAM nor devices.
    pub fn regions(&self) -> impl Iterator<Item = Region> {
        self.0.iter().map(|(range, &kind)| Region { range, kind })
    }

    /// Ranges backed by RAM. Adjacent regions are joined.
    pub(crate) fn ram_ranges(&self) -> Vec<AddressRange> {
        let mut ranges: Vec<AddressRange> = Vec::new();
        for Region { range, .. } in self.regions().filter(|r| r.kind.is_ram()) {
            match ranges.last_mut() {
                Some(last) if last.end() == range.start() => {
                    // Both ends were checked, so the joined range is valid too.
                    *last = AddressRange::constant(last.start(), last.len() + range.len());
                }
                _ => ranges.push(range),
            }
        }
        ranges
    }

    /// Whether a device can be placed at `range`: it must be inside one region
    /// that is meant for devices.
    pub(crate) fn accepts_device(&self, range: AddressRange) -> bool {
        self.0
            .find(range.start(), range.len())
            .is_some_and(|(_, kind)| kind.holds_devices())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(start: u64, len: u64, kind: RegionKind) -> Region {
        let range = AddressRange::new(start, len).unwrap();
        Region { range, kind }
    }

    fn ram(map: &AddressMap) -> Vec<(u64, u64)> {
        let ranges = map.ram_ranges();
        ranges.iter().map(|r| (r.start(), r.end())).collect()
    }

    #[test]
    fn invalid_layouts_are_rejected() {
        use RegionKind::{PciWindow, Ram};
        let error = |regions: &[Region]| match AddressMap::new(regions.iter().copied()) {
            Err(LayoutError::Range(e)) => e,
            other => panic!("{other:?}"),
        };
        assert!(matches!(
            error(&[region(0, 0x3000, Ram), region(0x2000, 0x1000, PciWindow)]),
            RangeError::Overlap { .. }
        ));
        for (start, len) in [(0x800, 0x1000), (0x1000, 0x800)] {
            assert!(matches!(
                error(&[region(start, len, Ram)]),
                RangeError::Unaligned(_)
            ));
        }
        assert!(matches!(
            error(&[region((1 << 52) - 0x1000, 0x2000, Ram)]),
            RangeError::TooHigh(_)
        ));
    }

    #[test]
    fn fixed_regions_are_always_reserved() {
        let empty = AddressMap::new([]).unwrap();
        for address in [
            0xfee0_0000,
            0xfeef_f000,
            0xfef0_0000,
            0xfef0_1000,
            0xfef0_3000,
            0xfd_0000_0000,
            0xff_ffff_f000,
        ] {
            let page = region(address, 0x1000, RegionKind::Ram);
            assert!(AddressMap::new([page]).is_err(), "{address:#x}");
            assert!(!empty.accepts_device(page.range), "{address:#x}");
        }
        assert_eq!(empty.regions().count(), FIXED_REGIONS.len());
        let after = region(0xfef0_4000, 0x1000, RegionKind::Ram);
        assert!(AddressMap::new([after]).is_ok());
    }

    #[test]
    fn direct_boot_moves_ram_around_the_holes() {
        let map = |size| AddressMap::direct_boot(size).unwrap();
        let page = PAGE_SIZE;
        assert_eq!(ram(&map(128 * MIB)), [(0, 128 * MIB)]);
        assert_eq!(ram(&map(3 * GIB)), [(0, 3 * GIB)]);
        assert_eq!(
            ram(&map(3 * GIB + page)),
            [(0, 3 * GIB), (4 * GIB, 4 * GIB + page)]
        );
        // 3 GiB below the 32-bit hole and 1008 GiB below the AMD IOMMU hole.
        assert_eq!(ram(&map(1011 * GIB)), [(0, 3 * GIB), (4 * GIB, 1012 * GIB)]);
        assert_eq!(
            ram(&map(1011 * GIB + page)),
            [
                (0, 3 * GIB),
                (4 * GIB, 1012 * GIB),
                (1024 * GIB, 1024 * GIB + page)
            ]
        );
    }

    #[test]
    fn direct_boot_lists_what_a_memory_map_needs() {
        let map = AddressMap::direct_boot(4 * GIB).unwrap();
        let regions: Vec<_> = map
            .regions()
            .map(|r| (r.range.start(), r.range.end(), r.kind))
            .collect();
        assert_eq!(
            regions,
            [
                (0, 0xa_0000, RegionKind::Ram),
                (0xa_0000, 0x10_0000, RegionKind::LegacyRam),
                (0x10_0000, 0xc000_0000, RegionKind::Ram),
                (0xc000_0000, 0xe000_0000, RegionKind::PciWindow),
                (0xe000_0000, 0xf000_0000, RegionKind::PciConfig),
                (0xfec0_0000, 0xfec0_1000, RegionKind::IoApic),
                (0xfed4_0000, 0xfed4_6000, RegionKind::Tpm),
                (0xfee0_0000, 0xfef0_0000, RegionKind::LocalApic),
                (0xfef0_0000, 0xfef0_1000, RegionKind::IdentityMap),
                (0xfef0_1000, 0xfef0_4000, RegionKind::Tss),
                (0x1_0000_0000, 0x1_4000_0000, RegionKind::Ram),
                (0xfd_0000_0000, 0x100_0000_0000, RegionKind::HostReserved),
            ]
        );
    }

    #[test]
    fn direct_boot_rejects_unusable_sizes() {
        for size in [0, MIB, 2 * MIB + 1] {
            let error = AddressMap::direct_boot(size).unwrap_err();
            assert_eq!(error, LayoutError::RamSize(size));
        }
        for size in [1 << 52, u64::MAX - 0xfff] {
            let error = AddressMap::direct_boot(size).unwrap_err();
            assert!(matches!(error, LayoutError::Range(_)), "{error}");
        }
    }

    #[test]
    fn devices_must_fit_in_one_device_region() {
        let map = AddressMap::direct_boot(4 * GIB).unwrap();
        let accepts = |start, len| map.accepts_device(AddressRange::new(start, len).unwrap());
        assert!(accepts(0xc000_0000, 0x10));
        assert!(accepts(0xfec0_0000, 0x1000));
        assert!(!accepts(0xbfff_fff0, 0x20), "over the end of RAM");
        assert!(!accepts(0xdfff_f000, 0x2000), "over two regions");
        assert!(!accepts(0xf000_0000, 0x1000), "in no region");
    }
}
