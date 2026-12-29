//! Layout of the guest physical address space (S-M1, D-4).
//!
//! An [`AddressMap`] is built once from a list of declared regions and does not
//! change while the VM exists (S-G5). Devices are placed inside its regions by
//! [`crate::bus::BusEditor`].

use std::fmt;

use crate::range_map::{AddressRange, RangeError, RangeMap};
use crate::saved::ItemError;
use crate::saved::format::{
    Item, LIST_MIN_LEN, Layout, Reader, codes, list, read_list, record, write_list,
};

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

/// More than any layout has. This limits what a saved state can contain.
const MAX_REGIONS: usize = 32;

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

/// I/O ports for the BARs of PCI devices. All other devices of the VMM use lower ports
/// (S-A3).
const PCI_PORTS: AddressRange = AddressRange::constant(0x1000, 0xf000);

/// Largest number of physical address bits that the layout uses. Firmware with 4-level
/// page tables has the same limit (S-F4).
pub(crate) const MAX_ADDRESS_BITS: u32 = 46;
/// Size of the window for 64-bit BARs if a quarter of the address space is not possible
/// (S-F4). RAM ends at a multiple of it for this calculation.
const SMALL_PCI_WINDOW: u64 = 32 * GIB;
/// Devices must not use the end of the physical address space, which some guests cannot
/// handle (S-M1).
const UNUSED_END: u64 = 64 << 10;

const HIGH_RAM_START: u64 = 4 * GIB;
/// End of low RAM for UEFI and direct boot (D-13, D-17).
const LOW_RAM_END: u64 = 3 * GIB;

/// The registers of the device for the UEFI variables ([`crate::uefi_variables`]), and the rest of
/// their page. The firmware expects them here if it finds them in the configuration device (S-S2).
pub(crate) const UEFI_VARIABLES: AddressRange = AddressRange::constant(0xfef1_0000, PAGE_SIZE);

/// UEFI firmware puts 32-bit BARs here if low RAM does not go further (S-F4).
const LOW_PCI_WINDOW_START: u64 = 2 * GIB;
/// The smallest VM that UEFI firmware was tested with.
const MIN_UEFI_RAM: u64 = 256 * MIB;
/// The image of UEFI firmware, right below 4 GiB, where vCPUs begin (S-F1).
pub(crate) const FIRMWARE: AddressRange = AddressRange::constant(0xffc0_0000, 4 * MIB);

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
    /// PCI BARs, and nothing else. Memory maps must not report it as reserved (S-M2).
    PciWindow,
    /// PCI configuration space (MMCONFIG), when the guest has enabled it.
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
    /// The image of the firmware. The guest can read and execute it, but not change it.
    Firmware,
    /// The registers of the device for the UEFI variables. The firmware tells the operating system about
    /// them.
    UefiVariables,
}

codes!(RegionKind: u8 as "the use of an address range" {
    Ram = 1,
    LegacyRam = 2,
    PciWindow = 3,
    PciConfig = 4,
    IoApic = 5,
    Tpm = 6,
    LocalApic = 7,
    IdentityMap = 8,
    Tss = 9,
    HostReserved = 10,
    Firmware = 11,
    UefiVariables = 12,
});

impl RegionKind {
    /// Whether the region is RAM, which the guest can change.
    fn is_ram(self) -> bool {
        matches!(self, Self::Ram | Self::LegacyRam)
    }

    /// Whether the region is for devices that never move.
    fn holds_fixed_devices(self) -> bool {
        match self {
            Self::IoApic | Self::Tpm | Self::UefiVariables => true,
            Self::Ram
            | Self::LegacyRam
            | Self::PciWindow
            | Self::PciConfig
            | Self::LocalApic
            | Self::IdentityMap
            | Self::Tss
            | Self::HostReserved
            | Self::Firmware => false,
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

/// A region in a saved state, where the range can still be wrong.
struct SavedRegion {
    start: u64,
    len: u64,
    kind: RegionKind,
}

record!(SavedRegion {
    start: u64,
    len: u64,
    kind: RegionKind,
});

/// Why a layout cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutError {
    /// A region is invalid or overlaps another one.
    Range(RangeError),
    /// The RAM size is not a multiple of the page size or not larger than 1 MiB.
    RamSize(u64),
    /// The RAM size of a VM that starts from UEFI firmware is not a multiple of the page size or
    /// is less than 256 MiB.
    UefiRamSize(u64),
    /// The window for 64-bit BARs, whose place follows from the end of RAM and the size
    /// of the physical address space, overlaps RAM or is outside that space.
    NoPciWindow {
        /// Number of physical address bits of the guest.
        bits: u32,
    },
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
            Self::UefiRamSize(size) => write!(
                f,
                "RAM size {size:#x} is not a multiple of 4 KiB of at least 256 MiB, which UEFI \
                 firmware needs"
            ),
            Self::NoPciWindow { bits } => write!(
                f,
                "there is no room for 64-bit PCI BARs between RAM and the end of the {bits}-bit \
                 physical address space; give the VM less RAM or use a host with more \
                 physical address bits"
            ),
        }
    }
}

impl std::error::Error for LayoutError {}

/// Where BARs can be. The ACPI tables tell the guest exactly the same (S-E4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PciWindows {
    /// Memory below 4 GiB.
    pub(crate) memory_32: Option<AddressRange>,
    /// Memory above 4 GiB.
    pub(crate) memory_64: Option<AddressRange>,
    /// I/O ports.
    pub(crate) ports: AddressRange,
}

/// The window for 64-bit BARs in an address space of `bits` bits whose RAM ends at
/// `ram_end` (S-F4).
///
/// This has to be the window that UEFI firmware chooses, even if another one would be free.
///
/// The result does not overlap `reserved`, but it can overlap RAM if it had to move. The
/// caller must refuse that.
fn pci_window_64(
    ram_end: u64,
    bits: u32,
    reserved: AddressRange,
) -> Result<AddressRange, LayoutError> {
    let space_end = 1_u64 << bits.min(MAX_ADDRESS_BITS);
    let no_room = LayoutError::NoPciWindow { bits };
    let after_ram = ram_end
        .max(HIGH_RAM_START)
        .checked_next_multiple_of(SMALL_PCI_WINDOW)
        .ok_or(no_room)?;
    let quarter = space_end / 4;
    let large = quarter > SMALL_PCI_WINDOW && after_ram.saturating_add(quarter) < space_end;
    let window = if large {
        AddressRange::new(space_end - quarter, quarter)
    } else {
        AddressRange::new(after_ram, SMALL_PCI_WINDOW)
    };
    let mut window = window.map_err(|_| no_room)?;
    if window.overlaps(reserved) {
        // Down to the next multiple of the size, which keeps large BARs possible.
        let len = window.len();
        let start = reserved.start().checked_sub(len).ok_or(no_room)?;
        window = AddressRange::new(start - start % len, len)?;
    }
    if window.end() > space_end {
        return Err(no_room);
    }
    let end = window.end().min(space_end - UNUSED_END);
    Ok(AddressRange::new(window.start(), end - window.start())?)
}

/// The sizes of RAM below `size` after which the windows for BARs can change, from the largest to the
/// smallest. Each is the largest one with its windows, for UEFI and for direct boot.
pub(crate) fn ram_before_changes(size: u64) -> impl Iterator<Item = u64> {
    const SPACE: u64 = 1 << MAX_ADDRESS_BITS;
    let below_hole = AMD_IOMMU_HOLE.start() - (HIGH_RAM_START - LOW_RAM_END);
    let multiples = (1..=SPACE / SMALL_PCI_WINDOW)
        .rev()
        .map(|n| n * SMALL_PCI_WINDOW);
    let sizes = multiples.map(move |end| match end.checked_sub(AMD_IOMMU_HOLE.end()) {
        Some(above) => below_hole + above,
        None => end - (HIGH_RAM_START - LOW_RAM_END),
    });
    sizes
        .chain([LOW_PCI_WINDOW_START])
        .filter(move |&s| s < size)
}

/// The regions of a VM, sorted by address and free of overlaps.
#[derive(Debug, Clone, PartialEq, Eq)]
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
    /// hole at 1 TiB. `address_bits` is the number of physical address bits that the
    /// guest can use ([`Host::guest_address_bits`]). The position of the window for
    /// 64-bit BARs depends on it.
    ///
    /// Saved VMs have [`MachineVersion::DirectBoot3`] with exactly these layouts. Other layouts
    /// need a new version, and the old one must keep these.
    ///
    /// [`MachineVersion::DirectBoot3`]: crate::saved::MachineVersion::DirectBoot3
    /// [`Host::guest_address_bits`]: crate::host::Host::guest_address_bits
    pub fn direct_boot(ram_size: u64, address_bits: u32) -> Result<Self, LayoutError> {
        if ram_size <= MIB || !ram_size.is_multiple_of(PAGE_SIZE) {
            return Err(LayoutError::RamSize(ram_size));
        }
        Self::for_pc(ram_size, address_bits, LOW_RAM_END, [])
    }

    /// The layout for a VM that starts from UEFI firmware, with `ram_size` bytes of RAM.
    ///
    /// The firmware assigns all BARs again, so the windows are where it puts them (S-F4), and a
    /// VM is refused if they are not free there. RAM is where direct boot has it. `address_bits`
    /// must come from `cpuid::uefi_address_bits`, and the guest must find it in its CPUID.
    ///
    /// Saved VMs have [`MachineVersion::Uefi1`] with exactly these layouts, as with
    /// [`Self::direct_boot`].
    ///
    /// [`MachineVersion::Uefi1`]: crate::saved::MachineVersion::Uefi1
    pub fn uefi(ram_size: u64, address_bits: u32) -> Result<Self, LayoutError> {
        Self::for_uefi(ram_size, address_bits, false)
    }

    /// As [`Self::uefi`], with the device for the UEFI variables. This is another machine
    /// ([`MachineVersion::UefiVariables1`]).
    ///
    /// [`MachineVersion::UefiVariables1`]: crate::saved::MachineVersion::UefiVariables1
    pub fn uefi_with_variables(ram_size: u64, address_bits: u32) -> Result<Self, LayoutError> {
        Self::for_uefi(ram_size, address_bits, true)
    }

    fn for_uefi(
        ram_size: u64,
        address_bits: u32,
        has_variables: bool,
    ) -> Result<Self, LayoutError> {
        if ram_size < MIN_UEFI_RAM || !ram_size.is_multiple_of(PAGE_SIZE) {
            return Err(LayoutError::UefiRamSize(ram_size));
        }
        let window_32 = if ram_size <= LOW_PCI_WINDOW_START {
            LOW_PCI_WINDOW_START
        } else {
            LOW_RAM_END
        };
        let firmware = Region {
            range: FIRMWARE,
            kind: RegionKind::Firmware,
        };
        let variables = has_variables.then_some(Region {
            range: UEFI_VARIABLES,
            kind: RegionKind::UefiVariables,
        });
        let regions = [firmware].into_iter().chain(variables);
        Self::for_pc(ram_size, address_bits, window_32, regions)
    }

    /// The common part of the layouts, with `others`. The window for 32-bit BARs begins at
    /// `window_32`.
    fn for_pc(
        ram_size: u64,
        address_bits: u32,
        window_32: u64,
        others: impl IntoIterator<Item = Region>,
    ) -> Result<Self, LayoutError> {
        let low = ram_size.min(LOW_RAM_END);
        let below_hole = (ram_size - low).min(AMD_IOMMU_HOLE.start() - HIGH_RAM_START);
        let above_hole = ram_size - low - below_hole;

        let mut regions = Vec::new();
        for (start, len, kind) in [
            (0, 640 << 10, RegionKind::Ram),
            (640 << 10, 384 << 10, RegionKind::LegacyRam),
            (MIB, low - MIB, RegionKind::Ram),
            (
                window_32,
                PCI_CONFIG.start() - window_32,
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
        let ram_end = regions.last().map_or(0, |last| last.range.end());
        let window = pci_window_64(ram_end, address_bits, AMD_IOMMU_HOLE)?;
        if regions.iter().any(|r| r.range.overlaps(window)) {
            return Err(LayoutError::NoPciWindow { bits: address_bits });
        }
        regions.push(Region {
            range: window,
            kind: RegionKind::PciWindow,
        });
        regions.extend(others);
        Self::new(regions)
    }

    /// Whether [`Self::direct_boot`] gives this layout for any RAM size and any host.
    pub(crate) fn is_direct_boot(&self) -> bool {
        let ram_size = self.ram_size();
        // More bits make no difference.
        (0..=MAX_ADDRESS_BITS)
            .any(|bits| Self::direct_boot(ram_size, bits).is_ok_and(|map| map == *self))
    }

    /// Whether [`Self::uefi`] gives this layout for any RAM size and these bits.
    pub(crate) fn is_uefi(&self, address_bits: u32, has_variables: bool) -> bool {
        let expected = Self::for_uefi(self.ram_size(), address_bits, has_variables);
        expected.is_ok_and(|map| map == *self)
    }

    /// Bytes of RAM.
    pub(crate) fn ram_size(&self) -> u64 {
        self.ram_ranges().iter().map(|range| range.len()).sum()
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

    /// Whether a device that never moves can be placed at `range`: it must be inside
    /// one region that is meant for that.
    pub(crate) fn accepts_fixed_device(&self, range: AddressRange) -> bool {
        self.0
            .find(range.start(), range.len())
            .is_some_and(|(_, kind)| kind.holds_fixed_devices())
    }

    /// The same for I/O ports.
    pub(crate) fn accepts_fixed_ports(&self, range: AddressRange) -> bool {
        !range.overlaps(PCI_PORTS)
    }

    /// Whether MMCONFIG has its place in this layout.
    pub(crate) fn has_pci_config(&self) -> bool {
        let mut regions = self.regions();
        regions.any(|r| r.kind == RegionKind::PciConfig && r.range == PCI_CONFIG)
    }

    /// Whether the VM has the device for the UEFI variables.
    pub(crate) fn has_uefi_variables(&self) -> bool {
        self.regions().any(|r| r.kind == RegionKind::UefiVariables)
    }

    /// Where the image of the firmware is, if the VM starts from firmware.
    pub(crate) fn firmware(&self) -> Option<AddressRange> {
        let mut regions = self.regions();
        let region = regions.find(|r| r.kind == RegionKind::Firmware);
        region.map(|r| r.range)
    }

    /// Where BARs can be.
    pub(crate) fn pci_windows(&self) -> PciWindows {
        let window = |below_4_gib| {
            let mut windows = self.regions().filter(|r| r.kind == RegionKind::PciWindow);
            let window = windows.find(|r| (r.range.end() <= HIGH_RAM_START) == below_4_gib);
            window.map(|r| r.range)
        };
        PciWindows {
            memory_32: window(true),
            memory_64: window(false),
            ports: PCI_PORTS,
        }
    }
}

/// A list of all regions, also of those that every VM has.
impl Item<ItemError> for AddressMap {
    const MIN_LEN: usize = LIST_MIN_LEN;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), ItemError> {
        // Fails to compile if there is more than the regions.
        let Self(_) = self;
        let regions = self.regions().map(|Region { range, kind }| SavedRegion {
            start: range.start(),
            len: range.len(),
            kind,
        });
        write_list(&regions.collect::<Vec<_>>(), MAX_REGIONS, out)
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, ItemError> {
        const WRONG: ItemError = ItemError::Value("the address ranges");

        let regions = read_list(input, MAX_REGIONS)?.into_iter();
        let regions = regions.map(|SavedRegion { start, len, kind }| {
            let range = AddressRange::new(start, len).map_err(|_| WRONG)?;
            Ok::<_, ItemError>(Region { range, kind })
        });
        let regions = regions.collect::<Result<Vec<_>, _>>()?;
        let is_fixed = |region: &Region| FIXED_REGIONS.iter().any(|f| f.kind == region.kind);
        let map = Self::new(regions.iter().copied().filter(|r| !is_fixed(r)));
        let map = map.map_err(|_| WRONG)?;
        // This also finds a wrong order, and fixed regions that are missing or somewhere else.
        if map.regions().eq(regions) {
            Ok(map)
        } else {
            Err(WRONG)
        }
    }

    fn layout(layout: &mut Layout) -> String {
        list(&SavedRegion::layout(layout), MAX_REGIONS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::saved::format::read_all;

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
            assert!(!empty.accepts_fixed_device(page.range), "{address:#x}");
        }
        assert_eq!(empty.regions().count(), FIXED_REGIONS.len());
        let after = region(0xfef0_4000, 0x1000, RegionKind::Ram);
        assert!(AddressMap::new([after]).is_ok());
    }

    #[test]
    fn direct_boot_moves_ram_around_the_holes() {
        let map = |size| AddressMap::direct_boot(size, 46).unwrap();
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
        let map = AddressMap::direct_boot(4 * GIB, 39).unwrap();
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
                (0x60_0000_0000, 0x7f_ffff_0000, RegionKind::PciWindow),
                (0xfd_0000_0000, 0x100_0000_0000, RegionKind::HostReserved),
            ]
        );
    }

    /// Whatever a VM can have must pass, or it cannot be saved.
    #[test]
    fn every_layout_for_direct_boot_is_recognized() {
        let mut sizes = vec![2 * MIB, 3 * MIB - PAGE_SIZE, 128 * MIB, 12 * TIB, 47 * TIB];
        for border in [3, 32, 33, 224, 352, 480, 511, 735, 959, 1011, 1100, 4096] {
            let border = border * GIB;
            sizes.extend([border - PAGE_SIZE, border, border + PAGE_SIZE]);
        }
        let mut layouts = 0;
        for size in sizes {
            for bits in 0..=64 {
                if let Ok(map) = AddressMap::direct_boot(size, bits) {
                    assert!(map.is_direct_boot(), "{size:#x} {bits}");
                    layouts += 1;
                }
            }
        }
        assert!(layouts > 300, "{layouts}");
    }

    #[test]
    fn other_layouts_are_recognized() {
        let map = AddressMap::direct_boot(4 * GIB, 39).unwrap();
        let regions: Vec<_> = map.regions().collect();
        let changed = |change: &dyn Fn(&mut Vec<Region>)| {
            let mut regions = regions.clone();
            change(&mut regions);
            let is_fixed = |r: &Region| FIXED_REGIONS.contains(r);
            AddressMap::new(regions.into_iter().filter(|r| !is_fixed(r))).unwrap()
        };
        assert!(changed(&|_| {}).is_direct_boot());
        for index in 0..regions.len() {
            if FIXED_REGIONS.contains(&regions[index]) {
                continue;
            }
            // Without the region, and with one that is smaller.
            let Region { range, kind } = regions[index];
            // A VM can have less RAM at the end.
            let last_ram = range.start() == HIGH_RAM_START;
            let without = changed(&|r| r.retain(|r| r.range != range));
            assert_eq!(without.is_direct_boot(), last_ram, "{index}");
            if range.len() > PAGE_SIZE {
                let shorter = region(range.start(), range.len() - PAGE_SIZE, kind);
                let shorter = changed(&|r| r[index] = shorter);
                assert_eq!(shorter.is_direct_boot(), last_ram, "{index}");
            }
        }
        for extra in [
            region(0xfed5_0000, PAGE_SIZE, RegionKind::Tpm),
            region(0xfec1_0000, PAGE_SIZE, RegionKind::IoApic),
            region(0xfed6_0000, PAGE_SIZE, RegionKind::Ram),
            region(5 * TIB, GIB, RegionKind::PciWindow),
        ] {
            assert!(!changed(&|r| r.push(extra)).is_direct_boot(), "{extra:?}");
        }
        let all_ram = |r: &mut Vec<Region>| {
            r.iter_mut().for_each(|r| {
                if r.kind == RegionKind::IoApic {
                    r.kind = RegionKind::Ram;
                }
            })
        };
        assert!(!changed(&all_ram).is_direct_boot());
        assert!(
            !AddressMap::new([region(0, 4 * MIB, RegionKind::Ram)])
                .unwrap()
                .is_direct_boot()
        );
    }

    #[test]
    fn saved_layouts_can_have_32_regions() {
        let write = |regions: usize| {
            let added = regions - FIXED_REGIONS.len();
            let pages = (0..added).map(|i| region(i as u64 * 0x2000, 0x1000, RegionKind::Ram));
            let map = AddressMap::new(pages).unwrap();
            let mut data = Vec::new();
            map.write(&mut data).map(|()| data)
        };
        assert_eq!(write(32).unwrap().len(), 4 + 32 * 17);
        let error = ItemError::TooMany { count: 33, max: 32 };
        assert_eq!(write(33), Err(error));
    }

    #[test]
    fn layouts_for_uefi_can_be_written_and_read() {
        let map = AddressMap::uefi(4 * GIB, 46).unwrap();
        let mut data = Vec::new();
        map.write(&mut data).unwrap();
        // The number of the use in the documented format, after the start and the length.
        let mut image = Vec::new();
        image.extend(0xffc0_0000_u64.to_le_bytes());
        image.extend((4 * MIB).to_le_bytes());
        image.push(11);
        assert_eq!(data[4..].chunks(17).filter(|r| *r == image).count(), 1);
        assert_eq!(read_all(&data, 1 << 20), Ok(map));

        let map = AddressMap::uefi_with_variables(4 * GIB, 46).unwrap();
        let mut data = Vec::new();
        map.write(&mut data).unwrap();
        let mut device = Vec::new();
        device.extend(0xfef1_0000_u64.to_le_bytes());
        device.extend(PAGE_SIZE.to_le_bytes());
        device.push(12);
        assert_eq!(data[4..].chunks(17).filter(|r| *r == device).count(), 1);
        assert_eq!(read_all(&data, 1 << 20), Ok(map));
    }

    #[test]
    fn direct_boot_rejects_unusable_sizes() {
        for size in [0, MIB, 2 * MIB + 1] {
            let error = AddressMap::direct_boot(size, 52).unwrap_err();
            assert_eq!(error, LayoutError::RamSize(size));
        }
        for size in [1 << 52, u64::MAX - 0xfff] {
            let error = AddressMap::direct_boot(size, 52).unwrap_err();
            assert!(
                matches!(
                    error,
                    LayoutError::Range(_) | LayoutError::NoPciWindow { .. }
                ),
                "{error}"
            );
        }
    }

    #[test]
    fn devices_must_fit_in_one_device_region() {
        let map = AddressMap::direct_boot(4 * GIB, 39).unwrap();
        let accepts = |start, len| map.accepts_fixed_device(AddressRange::new(start, len).unwrap());
        assert!(accepts(0xfed4_0000, 0x10));
        assert!(accepts(0xfec0_0000, 0x1000));
        assert!(!accepts(0xfed4_5ff0, 0x20), "over the end of the region");
        assert!(!accepts(0xbfff_f000, 0x1000), "RAM");
        assert!(!accepts(0xc000_0000, 0x10), "only for BARs");
        assert!(!accepts(0xe000_0000, 0x1000), "only for MMCONFIG");
        assert!(!accepts(0xf000_0000, 0x1000), "in no region");
        let ports = |start, len| map.accepts_fixed_ports(AddressRange::new(start, len).unwrap());
        assert!(ports(0xcf8, 8) && ports(0xff8, 8));
        assert!(!ports(0xff8, 9) && !ports(0xfff8, 8), "only for BARs");
    }

    #[test]
    fn the_64_bit_window_follows_from_the_address_width() {
        const TOP: u64 = 0x1_0000;
        let window = |ram_end, bits| {
            let range = pci_window_64(ram_end, bits, AMD_IOMMU_HOLE).unwrap();
            (range.start(), range.end())
        };
        // A quarter of the address space at its end, without the last 64 KiB.
        for bits in [46, 48, 52] {
            assert_eq!(window(GIB, bits), (48 * TIB, 64 * TIB - TOP), "{bits}");
        }
        assert_eq!(window(GIB, 39), (384 * GIB, 512 * GIB - TOP));
        // The widest space for which a quarter is not more than 32 GiB, and the next.
        assert_eq!(window(GIB, 37), (32 * GIB, 64 * GIB));
        assert_eq!(window(GIB, 38), (192 * GIB, 256 * GIB - TOP));
        assert_eq!(window(GIB, 36), (32 * GIB, 64 * GIB - TOP));

        // RAM ends at the last place that leaves the quarter free, and after it. The
        // rounded end has to be below the quarter, not equal to it.
        assert_eq!(window(352 * GIB, 39), (384 * GIB, 512 * GIB - TOP));
        assert_eq!(window(352 * GIB + 1, 39), (384 * GIB, 416 * GIB));
        assert_eq!(window(385 * GIB, 39), (416 * GIB, 448 * GIB));
        assert_eq!(window(480 * GIB, 39), (480 * GIB, 512 * GIB - TOP));
        for (ram_end, bits) in [(480 * GIB + 1, 39), (33 * GIB, 36), (GIB, 32), (GIB, 0)] {
            let error = pci_window_64(ram_end, bits, AMD_IOMMU_HOLE).unwrap_err();
            assert_eq!(error, LayoutError::NoPciWindow { bits });
        }
        assert!(pci_window_64(u64::MAX, 46, AMD_IOMMU_HOLE).is_err());
    }

    /// Between two of the sizes, the windows stay the same.
    #[test]
    fn all_changes_of_the_windows_are_known() {
        const SPACE: u64 = 1 << MAX_ADDRESS_BITS;
        for bits in [36, 37, 39, 40, 41, 42, 44, 46] {
            for layout in [AddressMap::uefi, AddressMap::direct_boot] {
                let windows = |ram| layout(ram, bits).map(|map| map.pci_windows());
                let mut smaller = ram_before_changes(SPACE).skip(1).chain([MIN_UEFI_RAM]);
                let mut count = 0;
                for ram in ram_before_changes(SPACE) {
                    let after = smaller.next().unwrap() + PAGE_SIZE;
                    assert!(after < ram);
                    let middle = (after + (ram - after) / 2) / PAGE_SIZE * PAGE_SIZE;
                    assert_eq!(windows(after), windows(ram), "{bits} {ram:#x}");
                    assert_eq!(windows(middle), windows(ram), "{bits} {ram:#x}");
                    count += 1;
                }
                assert_eq!(count, SPACE / SMALL_PCI_WINDOW + 1);
            }
        }
        assert_eq!(ram_before_changes(2 * GIB).next(), None);
        assert_eq!(ram_before_changes(2 * GIB + 1).next(), Some(2 * GIB));
    }

    #[test]
    fn the_64_bit_window_avoids_reserved_ranges_and_ram() {
        let window = |ram| {
            let map = AddressMap::direct_boot(ram, 40)?;
            let range = map.pci_windows().memory_64.unwrap();
            Ok::<_, LayoutError>((range.start(), range.end()))
        };
        // The last quarter of 1 TiB contains the hole of the AMD IOMMU.
        assert_eq!(window(4 * GIB), Ok((512 * GIB, 768 * GIB)));
        // RAM has a hole of 1 GiB below 4 GiB.
        assert_eq!(window(511 * GIB), Ok((512 * GIB, 768 * GIB)));
        for ram in [511 * GIB + PAGE_SIZE, 600 * GIB, 735 * GIB] {
            assert_eq!(window(ram), Err(LayoutError::NoPciWindow { bits: 40 }));
        }
        // With more RAM the window is small and comes right after it.
        assert_eq!(window(735 * GIB + PAGE_SIZE), Ok((768 * GIB, 800 * GIB)));
        assert_eq!(window(959 * GIB), Ok((960 * GIB, 992 * GIB)));
        assert!(window(959 * GIB + PAGE_SIZE).is_err());
    }

    #[test]
    fn uefi_lists_all_regions() {
        let regions = |size| {
            let map = AddressMap::uefi(size, 39).unwrap();
            let regions = map.regions();
            regions
                .map(|r| (r.range.start(), r.range.end(), r.kind))
                .collect::<Vec<_>>()
        };
        let devices = [
            (0xe000_0000, 0xf000_0000, RegionKind::PciConfig),
            (0xfec0_0000, 0xfec0_1000, RegionKind::IoApic),
            (0xfed4_0000, 0xfed4_6000, RegionKind::Tpm),
            (0xfee0_0000, 0xfef0_0000, RegionKind::LocalApic),
            (0xfef0_0000, 0xfef0_1000, RegionKind::IdentityMap),
            (0xfef0_1000, 0xfef0_4000, RegionKind::Tss),
            (0xffc0_0000, 0x1_0000_0000, RegionKind::Firmware),
        ];
        let end = [
            (0x60_0000_0000, 0x7f_ffff_0000, RegionKind::PciWindow),
            (0xfd_0000_0000, 0x100_0000_0000, RegionKind::HostReserved),
        ];
        let mut expected = vec![
            (0, 0xa_0000, RegionKind::Ram),
            (0xa_0000, 0x10_0000, RegionKind::LegacyRam),
            (0x10_0000, 0x1000_0000, RegionKind::Ram),
            (0x8000_0000, 0xe000_0000, RegionKind::PciWindow),
        ];
        expected.extend(devices);
        expected.extend(end);
        assert_eq!(regions(256 * MIB), expected);

        let mut expected = vec![
            (0, 0xa_0000, RegionKind::Ram),
            (0xa_0000, 0x10_0000, RegionKind::LegacyRam),
            (0x10_0000, 0xc000_0000, RegionKind::Ram),
            (0xc000_0000, 0xe000_0000, RegionKind::PciWindow),
        ];
        expected.extend(devices);
        expected.push((0x1_0000_0000, 0x1_4000_0000, RegionKind::Ram));
        expected.extend(end);
        assert_eq!(regions(4 * GIB), expected);

        // Neither devices nor BARs can hide the image.
        let map = AddressMap::uefi(256 * MIB, 39).unwrap();
        assert!(!map.accepts_fixed_device(AddressRange::constant(0xffc0_0000, PAGE_SIZE)));
        assert!(map.accepts_fixed_device(IOAPIC));
    }

    /// S-S2. The other machine must stay as it is, because saved VMs have it.
    #[test]
    fn only_the_machine_with_variables_has_their_device() {
        for size in [256 * MIB, 4 * GIB, 2 * TIB] {
            let without = AddressMap::uefi(size, 46).unwrap();
            let with = AddressMap::uefi_with_variables(size, 46).unwrap();
            let device = region(0xfef1_0000, 0x1000, RegionKind::UefiVariables);
            let others: Vec<_> = with.regions().filter(|r| *r != device).collect();
            assert_eq!(others, without.regions().collect::<Vec<_>>());
            assert_eq!(with.regions().count(), others.len() + 1);
            assert!(with.has_uefi_variables() && !without.has_uefi_variables());
            let registers = AddressRange::constant(0xfef1_0000, 0x20);
            assert!(with.accepts_fixed_device(registers));
            assert!(!without.accepts_fixed_device(registers));
            // So it cannot be saved as another machine.
            assert!(with.is_uefi(46, true) && !with.is_uefi(46, false));
            assert!(without.is_uefi(46, false) && !without.is_uefi(46, true));
            assert!(!with.is_direct_boot() && !without.is_direct_boot());
        }
        let error = AddressMap::uefi_with_variables(MIB, 46).unwrap_err();
        assert_eq!(error, LayoutError::UefiRamSize(MIB));
    }

    /// Step 6 of S-F4.
    #[test]
    fn the_32_bit_window_for_uefi_follows_low_ram() {
        for (size, start) in [
            (256 * MIB, 2 * GIB),
            (2 * GIB - PAGE_SIZE, 2 * GIB),
            (2 * GIB, 2 * GIB),
            (2 * GIB + PAGE_SIZE, 3 * GIB),
            (3 * GIB, 3 * GIB),
            (3 * GIB + PAGE_SIZE, 3 * GIB),
            (2 * TIB, 3 * GIB),
        ] {
            let map = AddressMap::uefi(size, 46).unwrap();
            let window = map.pci_windows().memory_32.unwrap();
            assert_eq!((window.start(), window.end()), (start, 0xe000_0000));
            // RAM is where direct boot has it, and the 64-bit window too.
            let direct = AddressMap::direct_boot(size, 46).unwrap();
            assert_eq!(map.ram_ranges(), direct.ram_ranges());
            let total: u64 = map.ram_ranges().iter().map(|r| r.len()).sum();
            assert_eq!(total, size);
            assert_eq!(map.pci_windows().memory_64, direct.pci_windows().memory_64);
            // No saved VM for direct boot can have this layout.
            assert!(!map.is_direct_boot());
        }
    }

    #[test]
    fn uefi_needs_256_mib_in_whole_pages() {
        for size in [
            0,
            2 * MIB,
            256 * MIB - PAGE_SIZE,
            256 * MIB - 1,
            256 * MIB + 1,
            u64::MAX,
        ] {
            let error = AddressMap::uefi(size, 46).unwrap_err();
            assert_eq!(error, LayoutError::UefiRamSize(size));
        }
        for size in [1 << 52, u64::MAX - 0xfff] {
            assert!(AddressMap::uefi(size, 46).is_err(), "{size:#x}");
        }
    }

    /// The table and steps 1 and 2 of S-F4.
    #[test]
    fn uefi_is_refused_if_the_window_of_the_firmware_is_not_free() {
        const TOP: u64 = 0x1_0000;
        let window = |ram, bits| {
            let map = AddressMap::uefi(ram, bits)?;
            let range = map.pci_windows().memory_64.unwrap();
            Ok::<_, LayoutError>((range.start(), range.end()))
        };
        let refused = |bits| Err(LayoutError::NoPciWindow { bits });
        // The last quarter of 1 TiB contains the hole of the AMD IOMMU, so the window moves
        // down. That is possible until RAM ends at 512 GiB. From 736 GiB, the window is small
        // and follows RAM. RAM has a hole of 1 GiB below 4 GiB.
        for (ram_end, expected) in [
            (5 * GIB, Ok((512 * GIB, 768 * GIB))),
            (512 * GIB - PAGE_SIZE, Ok((512 * GIB, 768 * GIB))),
            (512 * GIB, Ok((512 * GIB, 768 * GIB))),
            (512 * GIB + PAGE_SIZE, refused(40)),
            (640 * GIB, refused(40)),
            (736 * GIB - PAGE_SIZE, refused(40)),
            (736 * GIB, refused(40)),
            (736 * GIB + PAGE_SIZE, Ok((768 * GIB, 800 * GIB))),
            (928 * GIB + PAGE_SIZE, Ok((960 * GIB, 992 * GIB))),
            (960 * GIB, Ok((960 * GIB, 992 * GIB))),
            // The small window would be in the hole. Below the hole there is RAM.
            (960 * GIB + PAGE_SIZE, refused(40)),
            (992 * GIB, refused(40)),
            // And here it would be after the end of the address space.
            (992 * GIB + PAGE_SIZE, refused(40)),
            (1012 * GIB, refused(40)),
        ] {
            assert_eq!(window(ram_end - GIB, 40), expected, "{ram_end:#x}");
        }
        // RAM after the hole.
        assert_eq!(window(1012 * GIB, 40), refused(40));
        assert_eq!(window(1012 * GIB, 46), Ok((48 * TIB, 64 * TIB - TOP)));
        // Other sizes of the address space.
        assert_eq!(window(4 * GIB, 36), Ok((32 * GIB, 64 * GIB - TOP)));
        assert_eq!(window(31 * GIB + PAGE_SIZE, 36), refused(36));
        assert_eq!(window(4 * GIB, 37), Ok((32 * GIB, 64 * GIB)));
        assert_eq!(window(351 * GIB, 39), Ok((384 * GIB, 512 * GIB - TOP)));
        assert_eq!(
            window(351 * GIB + PAGE_SIZE, 39),
            Ok((384 * GIB, 416 * GIB))
        );
        assert_eq!(window(479 * GIB + PAGE_SIZE, 39), refused(39));
        // RAM ends at 48 TiB minus 32 GiB, and after it.
        let last = 48 * TIB - 32 * GIB - 13 * GIB;
        assert_eq!(window(last, 46), Ok((48 * TIB, 64 * TIB - TOP)));
        assert_eq!(
            window(last + PAGE_SIZE, 46),
            Ok((48 * TIB, 48 * TIB + 32 * GIB))
        );
    }

    #[test]
    fn windows_are_told_apart_by_their_position() {
        let windows = AddressMap::direct_boot(4 * GIB, 46).unwrap().pci_windows();
        let start = |range: Option<AddressRange>| range.map(AddressRange::start);
        assert_eq!(start(windows.memory_32), Some(3 * GIB));
        assert_eq!(start(windows.memory_64), Some(48 * TIB));
        let windows = AddressMap::new([]).unwrap().pci_windows();
        assert_eq!((windows.memory_32, windows.memory_64), (None, None));
    }
}
