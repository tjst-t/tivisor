//! Direct boot of a Linux bzImage at its 64-bit entry point (S-V2, S-K2, D-24).
//!
//! The rules come from the Linux documents `Documentation/arch/x86/boot.rst` and
//! `zero-page.rst`. The kernel image is untrusted: every field is checked before it
//! is used, and nothing is written to the guest before all checks have passed.

use std::fmt;
use std::ops::Range;

use crate::acpi;
use crate::address_map::{AddressMap, PAGE_SIZE, RegionKind};
use crate::range_map::AddressRange;
use crate::smbios::{self, Hardware, SystemIdentity};
use crate::vcpu::Vcpu;
use crate::vm::{Vm, VmError};
use crate::vmgenid::{self, GenerationId};

// Structures for the start, all below 640 KiB. The kernel copies what it needs early
// and then uses this memory as ordinary RAM.
const GDT: u64 = 0x1000;
const ZERO_PAGE: u64 = 0x2000;
/// One page each for the top level, the second level, and the four page directories
/// that map the first 4 GiB.
const PAGE_TABLES: u64 = 0x3000;
const COMMAND_LINE: u64 = 0x1_0000;
const COMMAND_LINE_END: u64 = 0x9_0000;

/// End of the addresses that the initial page tables map.
const MAPPED_END: u64 = 4 << 30;
/// The kernel and the initramfs are placed above the first MiB.
const HIGH_MEMORY: u64 = 1 << 20;

// Offsets in the setup header, which are the same in the image and the zero page.
const SETUP_SECTS: usize = 0x1f1;
const SYSSIZE: usize = 0x1f4;
const VID_MODE: usize = 0x1fa;
const BOOT_FLAG: usize = 0x1fe;
const HEADER_LENGTH: usize = 0x201;
const HEADER_MAGIC: usize = 0x202;
const VERSION: usize = 0x206;
const TYPE_OF_LOADER: usize = 0x210;
const LOADFLAGS: usize = 0x211;
const CODE32_START: usize = 0x214;
const RAMDISK_IMAGE: usize = 0x218;
const RAMDISK_SIZE: usize = 0x21c;
const CMD_LINE_PTR: usize = 0x228;
const INITRD_ADDR_MAX: usize = 0x22c;
const KERNEL_ALIGNMENT: usize = 0x230;
const RELOCATABLE_KERNEL: usize = 0x234;
const XLOADFLAGS: usize = 0x236;
const CMDLINE_SIZE: usize = 0x238;
const PREF_ADDRESS: usize = 0x258;
const INIT_SIZE: usize = 0x260;
/// End of the fields above.
const HEADER_MIN_END: usize = 0x264;
/// The zero page has room for the header up to here.
const HEADER_MAX_END: usize = 0x290;

// Offsets in the zero page only.
const ACPI_RSDP_ADDR: usize = 0x070;
const E820_ENTRIES: usize = 0x1e8;
const E820_TABLE: usize = 0x2d0;
const E820_MAX_ENTRIES: usize = 128;
const E820_ENTRY_SIZE: usize = 20;

/// First version with `xloadflags`.
const MIN_VERSION: u16 = 0x020c;
const LOADED_HIGH: u8 = 1 << 0;
const XLF_KERNEL_64: u16 = 1 << 0;
const LOADER_UNDEFINED: u8 = 0xff;
const VIDEO_MODE_NORMAL: u16 = 0xffff;
const ENTRY_64_OFFSET: u64 = 0x200;
const SECTOR: usize = 512;

const CODE_SELECTOR: u16 = 0x10;
const DATA_SELECTOR: u16 = 0x18;
/// Two unused descriptors, then flat 64-bit code and flat data.
const GDT_ENTRIES: [u64; 4] = [0, 0, 0x00af_9b00_0000_ffff, 0x00cf_9300_0000_ffff];

/// What to boot.
#[derive(Debug, Clone, Copy)]
pub struct LinuxBoot<'a> {
    /// The bzImage.
    pub kernel: &'a [u8],
    /// The initramfs. Empty for none.
    pub initramfs: &'a [u8],
    /// The command line, without a terminating zero.
    pub command_line: &'a [u8],
    /// The VM Generation ID at the start (S-A7).
    pub generation_id: GenerationId,
    /// What the guest reads about the system (S-A6).
    pub identity: &'a SystemIdentity,
    /// The slots of the root ports for hotplug ([`PciRoot::hotplug_ports`]).
    ///
    /// [`PciRoot::hotplug_ports`]: crate::pci::PciRoot::hotplug_ports
    pub hotplug_ports: &'a [u8],
}

/// A kernel to boot without firmware, with what belongs to it. It is kept to boot it again
/// after each reset.
pub struct Kernel {
    /// The bzImage.
    pub image: Vec<u8>,
    /// The initramfs. Empty for none.
    pub initramfs: Vec<u8>,
    /// The command line, without a terminating zero.
    pub command_line: Vec<u8>,
}

impl Kernel {
    /// This bzImage without an initramfs, and with an empty command line.
    pub fn new(image: Vec<u8>) -> Self {
        Self {
            image,
            initramfs: Vec::new(),
            command_line: Vec::new(),
        }
    }

    pub(crate) fn source<'a>(
        &'a self,
        identity: &'a SystemIdentity,
        generation_id: GenerationId,
        hotplug_ports: &'a [u8],
    ) -> LinuxBoot<'a> {
        LinuxBoot {
            kernel: &self.image,
            initramfs: &self.initramfs,
            command_line: &self.command_line,
            generation_id,
            identity,
            hotplug_ports,
        }
    }
}

/// Why a kernel cannot be booted.
#[derive(Debug)]
pub enum BootError {
    /// The kernel is not a valid bzImage.
    InvalidKernel(&'static str),
    /// The kernel lacks a feature that direct boot needs.
    UnsupportedKernel(&'static str),
    /// The memory that the kernel needs is not one range of RAM below 4 GiB.
    KernelDoesNotFit {
        /// First address that the kernel uses.
        start: u64,
        /// Number of bytes that it needs.
        len: u64,
    },
    /// There is no room for the initramfs above the kernel and below the limit that
    /// the kernel sets.
    InitramfsTooLarge {
        /// Size of the initramfs.
        len: u64,
        /// Largest size that fits.
        max: u64,
    },
    /// The command line is longer than the kernel or the layout allows.
    CommandLineTooLong {
        /// Length of the command line.
        len: usize,
        /// Largest length that fits.
        max: usize,
    },
    /// The command line contains a zero byte, which would end it early.
    CommandLineHasZero,
    /// The memory map has more entries than the zero page can hold.
    TooManyMemoryRanges(usize),
    /// The tables for ACPI or SMBIOS are larger than the place for them.
    TablesTooLarge {
        /// Size of the tables.
        len: usize,
        /// Largest size that fits.
        max: usize,
    },
    /// The VM refused an operation.
    Vm(VmError),
}

impl From<VmError> for BootError {
    fn from(e: VmError) -> Self {
        Self::Vm(e)
    }
}

impl fmt::Display for BootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKernel(why) => write!(f, "the kernel is not a valid bzImage: {why}"),
            Self::UnsupportedKernel(why) => write!(f, "the kernel cannot be booted: {why}"),
            Self::KernelDoesNotFit { start, len } => write!(
                f,
                "the kernel needs {len:#x} bytes of RAM at {start:#x}, below 4 GiB"
            ),
            Self::InitramfsTooLarge { len, max } => write!(
                f,
                "the initramfs has {len} bytes, but only {max} fit between the kernel and its limit"
            ),
            Self::CommandLineTooLong { len, max } => write!(
                f,
                "the command line has {len} bytes, but at most {max} are possible"
            ),
            Self::CommandLineHasZero => write!(f, "the command line contains a zero byte"),
            Self::TooManyMemoryRanges(count) => write!(
                f,
                "the memory map needs {count} entries, but at most {E820_MAX_ENTRIES} are possible"
            ),
            Self::TablesTooLarge { len, max } => write!(
                f,
                "the tables about the machine have {len} bytes, but only {max} fit"
            ),
            Self::Vm(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for BootError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Vm(e) => Some(e),
            _ => None,
        }
    }
}

/// Finds the errors of [`boot`] that do not depend on the VM, before there is one.
pub(crate) fn check(map: &AddressMap, source: &LinuxBoot) -> Result<(), BootError> {
    Plan::new(map, source).map(|_| ())
}

/// Loads the kernel into the RAM of `vm` and prepares the vCPUs. The first one starts the
/// kernel, and the kernel starts the others.
///
/// `vcpus` are all vCPUs of the VM, as [`Vm::create_vcpus`] returns them. There must be
/// at least one.
///
/// The tables for the kernel describe the interrupt controllers, the power management
/// and the PCI root, so the caller also has to call
/// [`Interrupts::attach`](crate::interrupts::Interrupts::attach),
/// [`PowerManagement::attach`](crate::power::PowerManagement::attach),
/// [`PciRoot::configure`](crate::pci::PciRoot::configure) and
/// [`PciRoot::attach`](crate::pci::PciRoot::attach).
pub fn boot(vm: &Vm, vcpus: &mut [Vcpu], source: &LinuxBoot) -> Result<(), BootError> {
    let plan = Plan::new(vm.address_map(), source)?;
    let apic_ids: Vec<_> = vcpus.iter().map(Vcpu::id).collect();
    let acpi = acpi::tables(&apic_ids, vm.address_map(), source.hotplug_ports);
    check_table_size(&acpi, acpi::START..smbios::START)?;
    let smbios = smbios::tables(&Hardware::of(vm, vcpus, source.identity)?);
    check_table_size(&smbios, smbios::START..smbios::END)?;

    vm.write_ram(plan.kernel_address, plan.kernel)?;
    vm.write_ram(plan.initramfs_address, source.initramfs)?;
    // The RAM of a new VM is zero, but the terminator should not depend on that.
    vm.write_ram(COMMAND_LINE, source.command_line)?;
    vm.write_ram(COMMAND_LINE + source.command_line.len() as u64, &[0])?;
    vm.write_ram(acpi::START, &acpi)?;
    vm.write_ram(smbios::START, &smbios)?;
    vmgenid::set(vm, source.generation_id)?;
    vm.write_ram(ZERO_PAGE, &plan.zero_page)?;
    vm.write_ram(GDT, GDT_ENTRIES.map(u64::to_le_bytes).as_flattened())?;
    vm.write_ram(PAGE_TABLES, &identity_page_tables())?;

    // Guests expect the same settings on all vCPUs.
    for vcpu in &mut *vcpus {
        vcpu.set_firmware_defaults()?;
    }
    set_entry_state(&mut vcpus[0], plan.kernel_address + ENTRY_64_OFFSET)?;
    Ok(())
}

/// Checks that a table fits into this range of addresses.
fn check_table_size(table: &[u8], place: Range<u64>) -> Result<(), BootError> {
    let max = (place.end - place.start) as usize;
    let len = table.len();
    if len > max {
        return Err(BootError::TablesTooLarge { len, max });
    }
    Ok(())
}

/// Puts the vCPU into 64-bit mode at `entry`, as `boot.rst` requires.
fn set_entry_state(vcpu: &mut Vcpu, entry: u64) -> Result<(), VmError> {
    const CR0_PE: u64 = 1 << 0;
    const CR0_ET: u64 = 1 << 4;
    const CR0_PG: u64 = 1 << 31;
    const CR4_PAE: u64 = 1 << 5;
    const EFER_LME: u64 = 1 << 8;
    const EFER_LMA: u64 = 1 << 10;

    let mut r = vcpu.registers()?;
    let s = &mut r.special;
    s.cr0 = CR0_PE | CR0_ET | CR0_PG;
    s.cr3 = PAGE_TABLES;
    s.cr4 = CR4_PAE;
    s.efer = EFER_LME | EFER_LMA;
    s.gdt.base = GDT;
    s.gdt.limit = (size_of_val(&GDT_ENTRIES) - 1) as u16;
    // Interrupts are disabled. An exception before the kernel installs its table is a
    // triple fault, which is reported.
    s.idt.base = 0;
    s.idt.limit = 0;

    s.cs.selector = CODE_SELECTOR;
    s.cs.type_ = 0b1011;
    s.cs.l = 1;
    s.cs.db = 0;
    for segment in [&mut s.ds, &mut s.es, &mut s.fs, &mut s.gs, &mut s.ss] {
        segment.selector = DATA_SELECTOR;
        segment.type_ = 0b0011;
        segment.l = 0;
        segment.db = 1;
    }
    for segment in [
        &mut s.cs, &mut s.ds, &mut s.es, &mut s.fs, &mut s.gs, &mut s.ss,
    ] {
        segment.base = 0;
        segment.limit = u32::MAX;
        segment.g = 1;
        segment.s = 1;
        segment.dpl = 0;
        segment.present = 1;
        segment.unusable = 0;
    }
    // 64-bit mode requires a busy 64-bit TSS.
    s.tr.type_ = 0b1011;

    r.general = kvm_bindings::kvm_regs {
        rip: entry,
        rsi: ZERO_PAGE,
        rflags: 2,
        ..Default::default()
    };
    vcpu.set_registers(&r)
}

/// Maps the first 4 GiB to the same addresses with 2 MiB pages.
fn identity_page_tables() -> Vec<u8> {
    const PRESENT_WRITABLE: u64 = 0b11;
    const LARGE_PAGE: u64 = 1 << 7;
    const ENTRIES: usize = 512;
    const DIRECTORIES: usize = 4;

    let table = |index: usize| (PAGE_TABLES + index as u64 * PAGE_SIZE) | PRESENT_WRITABLE;
    let mut entries = vec![0u64; (2 + DIRECTORIES) * ENTRIES];
    entries[0] = table(1);
    for i in 0..DIRECTORIES {
        entries[ENTRIES + i] = table(2 + i);
    }
    for (i, entry) in entries[2 * ENTRIES..].iter_mut().enumerate() {
        *entry = (i as u64) << 21 | LARGE_PAGE | PRESENT_WRITABLE;
    }
    entries.into_iter().flat_map(u64::to_le_bytes).collect()
}

/// The checked parts of a bzImage.
#[derive(Debug)]
struct Image<'a> {
    /// The setup header, which begins at `SETUP_SECTS`.
    header: &'a [u8],
    /// The part that runs in protected and 64-bit mode.
    kernel: &'a [u8],
    load_address: u64,
    init_size: u64,
    /// Highest address that the initramfs may occupy.
    initrd_addr_max: u64,
    cmdline_size: usize,
}

impl<'a> Image<'a> {
    fn parse(file: &'a [u8]) -> Result<Self, BootError> {
        use BootError::{InvalidKernel, UnsupportedKernel};

        let start = file
            .first_chunk::<HEADER_MIN_END>()
            .ok_or(InvalidKernel("it is too short"))?;
        if field(start, BOOT_FLAG) != [0x55, 0xaa] || field(start, HEADER_MAGIC) != *b"HdrS" {
            return Err(InvalidKernel("it has no setup header"));
        }
        if u16::from_le_bytes(field(start, VERSION)) < MIN_VERSION {
            return Err(UnsupportedKernel("its boot protocol is older than 2.12"));
        }
        let header_end = HEADER_MAGIC + usize::from(start[HEADER_LENGTH]);
        if !(HEADER_MIN_END..=HEADER_MAX_END).contains(&header_end) {
            return Err(InvalidKernel("the length of the setup header is wrong"));
        }
        let header = file
            .get(SETUP_SECTS..header_end)
            .ok_or(InvalidKernel("it is too short"))?;
        if start[LOADFLAGS] & LOADED_HIGH == 0 {
            return Err(UnsupportedKernel("it is a zImage"));
        }
        if u16::from_le_bytes(field(start, XLOADFLAGS)) & XLF_KERNEL_64 == 0 {
            return Err(UnsupportedKernel("it has no 64-bit entry point"));
        }
        if start[RELOCATABLE_KERNEL] == 0 {
            return Err(UnsupportedKernel("it is not relocatable"));
        }

        // Zero means 4 for historical reasons. The boot sector comes in addition.
        let setup_sectors = match start[SETUP_SECTS] {
            0 => 4,
            n => usize::from(n),
        };
        let kernel_size = u64::from(u32::from_le_bytes(field(start, SYSSIZE))) * 16;
        // A signature may follow the kernel. It is not loaded.
        let kernel = usize::try_from(kernel_size)
            .ok()
            .and_then(|size| file.get((setup_sectors + 1) * SECTOR..)?.get(..size))
            .ok_or(InvalidKernel("it is shorter than its header says"))?;
        if kernel_size <= ENTRY_64_OFFSET {
            return Err(InvalidKernel("it has no code at the entry point"));
        }

        let alignment = u64::from(u32::from_le_bytes(field(start, KERNEL_ALIGNMENT)));
        if !alignment.is_power_of_two() {
            return Err(InvalidKernel("its alignment is not a power of two"));
        }
        let load_address = u64::from_le_bytes(field(start, PREF_ADDRESS))
            .max(HIGH_MEMORY)
            .checked_next_multiple_of(alignment)
            .ok_or(InvalidKernel("its preferred address is too high"))?;

        Ok(Self {
            header,
            kernel,
            load_address,
            init_size: u32::from_le_bytes(field(start, INIT_SIZE)).into(),
            initrd_addr_max: u32::from_le_bytes(field(start, INITRD_ADDR_MAX)).into(),
            cmdline_size: u32::from_le_bytes(field(start, CMDLINE_SIZE)) as usize,
        })
    }

    /// The RAM that the kernel uses before it reads the memory map.
    fn window(&self) -> Result<AddressRange, BootError> {
        let start = self.load_address;
        let len = self.init_size.max(self.kernel.len() as u64);
        AddressRange::new(start, len)
            .ok()
            .filter(|w| w.end() <= MAPPED_END)
            .ok_or(BootError::KernelDoesNotFit { start, len })
    }
}

/// A field whose offset is known at compile time to be inside the header.
fn field<const N: usize>(start: &[u8; HEADER_MIN_END], offset: usize) -> [u8; N] {
    std::array::from_fn(|i| start[offset + i])
}

/// Where everything goes. Making a plan does not change the VM.
#[derive(Debug)]
struct Plan<'a> {
    kernel: &'a [u8],
    kernel_address: u64,
    initramfs_address: u64,
    zero_page: [u8; PAGE_SIZE as usize],
}

impl<'a> Plan<'a> {
    fn new(map: &AddressMap, source: &LinuxBoot<'a>) -> Result<Self, BootError> {
        let image = Image::parse(source.kernel)?;
        check_command_line(source.command_line, image.cmdline_size)?;

        let window = image.window()?;
        let ram = map
            .regions()
            .find(|r| r.kind == RegionKind::Ram && r.range.contains(window.start(), window.len()))
            .ok_or(BootError::KernelDoesNotFit {
                start: window.start(),
                len: window.len(),
            })?
            .range;
        let initramfs_address = place_initramfs(
            source.initramfs.len() as u64,
            window.end(),
            ram.end().min(image.initrd_addr_max + 1),
        )?;

        let mut zero_page = [0; PAGE_SIZE as usize];
        let mut put = |offset: usize, data: &[u8]| {
            zero_page[offset..offset + data.len()].copy_from_slice(data);
        };
        put(SETUP_SECTS, image.header);
        // `image.window` and `place_initramfs` keep these addresses below 4 GiB.
        let low = |address: u64| (address as u32).to_le_bytes();
        put(VID_MODE, &VIDEO_MODE_NORMAL.to_le_bytes());
        put(TYPE_OF_LOADER, &[LOADER_UNDEFINED]);
        put(CODE32_START, &low(image.load_address));
        put(RAMDISK_IMAGE, &low(initramfs_address));
        put(RAMDISK_SIZE, &low(source.initramfs.len() as u64));
        put(CMD_LINE_PTR, &low(COMMAND_LINE));
        put(ACPI_RSDP_ADDR, &acpi::START.to_le_bytes());
        let e820 = e820(map)?;
        put(E820_ENTRIES, &[e820.len() as u8]);
        put(E820_TABLE, e820.as_flattened());

        Ok(Self {
            kernel: image.kernel,
            kernel_address: image.load_address,
            initramfs_address,
            zero_page,
        })
    }
}

fn check_command_line(command_line: &[u8], kernel_max: usize) -> Result<(), BootError> {
    // Neither limit counts the terminating zero.
    let max = kernel_max.min((COMMAND_LINE_END - COMMAND_LINE - 1) as usize);
    let len = command_line.len();
    if len > max {
        return Err(BootError::CommandLineTooLong { len, max });
    }
    if command_line.contains(&0) {
        return Err(BootError::CommandLineHasZero);
    }
    Ok(())
}

/// Finds the last page boundary at which `len` bytes fit between `start` and `end`.
/// Without an initramfs, the address is 0.
fn place_initramfs(len: u64, start: u64, end: u64) -> Result<u64, BootError> {
    if len == 0 {
        return Ok(0);
    }
    let start = start.next_multiple_of(PAGE_SIZE);
    let end = end - end % PAGE_SIZE;
    match end.checked_sub(len) {
        Some(address) if address >= start => Ok(address - address % PAGE_SIZE),
        _ => Err(BootError::InitramfsTooLarge {
            len,
            max: end.saturating_sub(start),
        }),
    }
}

/// The memory map for the guest (S-M2).
fn e820(map: &AddressMap) -> Result<Vec<[u8; E820_ENTRY_SIZE]>, BootError> {
    const USABLE: u32 = 1;
    const RESERVED: u32 = 2;

    let mut ranges: Vec<(u64, u64, u32)> = Vec::new();
    for region in map.regions() {
        let kind = match region.kind {
            RegionKind::Ram => USABLE,
            // Linux could not assign these addresses to devices if they were listed.
            RegionKind::PciWindow => continue,
            RegionKind::LegacyRam
            | RegionKind::PciConfig
            | RegionKind::IoApic
            | RegionKind::Tpm
            | RegionKind::LocalApic
            | RegionKind::IdentityMap
            | RegionKind::Tss
            | RegionKind::HostReserved
            | RegionKind::Firmware
            | RegionKind::UefiVariables => RESERVED,
        };
        let (start, end) = (region.range.start(), region.range.end());
        match ranges.last_mut() {
            Some(last) if last.1 == start && last.2 == kind => last.1 = end,
            _ => ranges.push((start, end, kind)),
        }
    }
    if ranges.len() > E820_MAX_ENTRIES {
        return Err(BootError::TooManyMemoryRanges(ranges.len()));
    }
    let entries = ranges.into_iter().map(|(start, end, kind)| {
        let mut entry = [0; E820_ENTRY_SIZE];
        entry[..8].copy_from_slice(&start.to_le_bytes());
        entry[8..16].copy_from_slice(&(end - start).to_le_bytes());
        entry[16..].copy_from_slice(&kind.to_le_bytes());
        entry
    });
    Ok(entries.collect())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::address_map::Region;

    const NO_IDENTITY: SystemIdentity = SystemIdentity {
        uuid: None,
        serial_number: None,
    };
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    const INIT_SIZE_VALUE: u32 = 32 << 20;
    const LOAD: u64 = 16 * MIB;
    const WINDOW_END: u64 = LOAD + INIT_SIZE_VALUE as u64;

    fn set(image: &mut [u8], offset: usize, data: &[u8]) {
        image[offset..offset + data.len()].copy_from_slice(data);
    }

    /// A small image with a valid header: 2 setup sectors and 64 KiB of kernel.
    pub(crate) fn image() -> Vec<u8> {
        let mut image = vec![0; 3 * SECTOR];
        image.extend((0..0x1_0000u32).map(|i| i as u8 | 1));
        set(&mut image, SETUP_SECTS, &[2]);
        set(&mut image, SYSSIZE, &0x1000u32.to_le_bytes());
        set(&mut image, BOOT_FLAG, &[0x55, 0xaa]);
        set(&mut image, HEADER_LENGTH, &[0x6a]);
        set(&mut image, HEADER_MAGIC, b"HdrS");
        set(&mut image, VERSION, &0x020fu16.to_le_bytes());
        set(&mut image, LOADFLAGS, &[LOADED_HIGH]);
        set(&mut image, INITRD_ADDR_MAX, &0x7fff_ffffu32.to_le_bytes());
        set(&mut image, KERNEL_ALIGNMENT, &0x20_0000u32.to_le_bytes());
        set(&mut image, RELOCATABLE_KERNEL, &[1]);
        set(&mut image, XLOADFLAGS, &0x7fu16.to_le_bytes());
        set(&mut image, CMDLINE_SIZE, &2047u32.to_le_bytes());
        set(&mut image, PREF_ADDRESS, &LOAD.to_le_bytes());
        set(&mut image, INIT_SIZE, &INIT_SIZE_VALUE.to_le_bytes());
        image
    }

    /// The zero page for a VM with these addresses, whose kernel is [`image`].
    pub(crate) fn zero_page(map: &AddressMap) -> [u8; PAGE_SIZE as usize] {
        let source = LinuxBoot {
            kernel: &image(),
            initramfs: b"initramfs",
            command_line: b"console=ttyS0",
            generation_id: GenerationId::from_bytes([1; 16]),
            identity: &NO_IDENTITY,
            hotplug_ports: &[],
        };
        Plan::new(map, &source).unwrap().zero_page
    }

    fn plan<'a>(
        ram: u64,
        kernel: &'a [u8],
        initramfs: &'a [u8],
        command_line: &'a [u8],
    ) -> Result<Plan<'a>, BootError> {
        let source = LinuxBoot {
            kernel,
            initramfs,
            command_line,
            generation_id: GenerationId::from_bytes([1; 16]),
            identity: &NO_IDENTITY,
            hotplug_ports: &[],
        };
        Plan::new(&AddressMap::direct_boot(ram, 46).unwrap(), &source)
    }

    /// The error for an image with one changed field.
    fn error_with(offset: usize, data: &[u8]) -> BootError {
        let mut image = image();
        set(&mut image, offset, data);
        plan(128 * MIB, &image, &[], b"").expect_err("the image must be refused")
    }

    fn u32_at(zero_page: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(zero_page[offset..offset + 4].try_into().unwrap())
    }

    #[test]
    fn valid_kernel_is_planned() {
        let mut image = image();
        let kernel_end = image.len();
        image.extend(b"signature");
        let plan = plan(128 * MIB, &image, &[1; 5000], b"quiet").unwrap();
        assert_eq!(plan.kernel, &image[3 * SECTOR..kernel_end]);
        assert_eq!(plan.kernel_address, LOAD);
        assert_eq!(plan.initramfs_address, 128 * MIB - 0x2000);

        let page = &plan.zero_page;
        assert_eq!(page[HEADER_MAGIC..HEADER_MAGIC + 4], *b"HdrS");
        assert_eq!(
            page[ACPI_RSDP_ADDR..ACPI_RSDP_ADDR + 8],
            [0, 0, 0xe, 0, 0, 0, 0, 0]
        );
        assert_eq!(page[..ACPI_RSDP_ADDR], [0; ACPI_RSDP_ADDR]);
        assert_eq!(page[TYPE_OF_LOADER], 0xff);
        assert_eq!(u32_at(page, CODE32_START), LOAD as u32);
        assert_eq!(u32_at(page, RAMDISK_IMAGE), 128 * (MIB as u32) - 0x2000);
        assert_eq!(u32_at(page, RAMDISK_SIZE), 5000);
        assert_eq!(u32_at(page, CMD_LINE_PTR), COMMAND_LINE as u32);
        assert_eq!(page[HEADER_MAX_END..E820_TABLE], [0; 0x40]);
    }

    #[test]
    fn every_truncation_is_rejected() {
        let image = image();
        for len in (0..0x400).chain((0x400..image.len()).step_by(97)) {
            assert!(plan(128 * MIB, &image[..len], &[], b"").is_err(), "{len}");
        }
    }

    /// Fills every header byte with extreme values, one at a time and in groups.
    #[test]
    fn arbitrary_header_values_do_not_panic() {
        for offset in 0x1f0..HEADER_MAX_END {
            for len in [1, 2, 4, 8] {
                for value in [0, 1, 0x7f, 0x80, 0xff] {
                    let mut image = image();
                    set(&mut image, offset, &vec![value; len]);
                    for ram in [2 * MIB, 128 * MIB, 5 * GIB] {
                        if let Ok(plan) = plan(ram, &image, &[1; 100], b"a") {
                            let end = plan.kernel_address + plan.kernel.len() as u64;
                            assert!(plan.kernel_address >= MIB);
                            assert!(end <= plan.initramfs_address);
                            assert!(plan.initramfs_address + 100 <= ram.min(3 * GIB));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn broken_headers_are_rejected() {
        use BootError::{InvalidKernel, UnsupportedKernel};
        for (offset, data) in [
            (BOOT_FLAG, &[0, 0][..]),
            (HEADER_MAGIC, b"HdrT"),
            // Shorter than the fields in use, and longer than the zero page allows.
            (HEADER_LENGTH, &[0x61]),
            (HEADER_LENGTH, &[0x8f]),
            (SYSSIZE, &[0x01, 0x10, 0, 0]),
            (SYSSIZE, &[0xff; 4]),
            (SYSSIZE, &[0; 4]),
            (SETUP_SECTS, &[0xff]),
            // Zero stands for 4 sectors, which leaves too little for the kernel.
            (SETUP_SECTS, &[0]),
            (KERNEL_ALIGNMENT, &[0; 4]),
            (KERNEL_ALIGNMENT, &[3, 0, 0, 0]),
            (PREF_ADDRESS, &[0xff; 8]),
        ] {
            let error = error_with(offset, data);
            assert!(
                matches!(error, InvalidKernel(_)),
                "{offset:#x} {data:?}: {error}"
            );
        }
        for (offset, data) in [
            (VERSION, &[0x0b, 0x02][..]),
            (LOADFLAGS, &[0]),
            (XLOADFLAGS, &[0x7e, 0]),
            (RELOCATABLE_KERNEL, &[0]),
        ] {
            let error = error_with(offset, data);
            assert!(
                matches!(error, UnsupportedKernel(_)),
                "{offset:#x}: {error}"
            );
        }
    }

    #[test]
    fn kernel_must_fit_in_low_ram() {
        let fits = |ram| plan(ram, &image(), &[], b"").map(|_| ());
        assert!(fits(WINDOW_END).is_ok());
        assert!(matches!(
            fits(WINDOW_END - PAGE_SIZE),
            Err(BootError::KernelDoesNotFit { start: LOAD, .. })
        ));
        for (offset, data) in [
            (INIT_SIZE, &[0xff; 4][..]),
            (PREF_ADDRESS, &(5 * GIB).to_le_bytes()),
        ] {
            let mut image = image();
            set(&mut image, offset, data);
            // RAM exists at 5 GiB, but the page tables do not reach it.
            let error = plan(8 * GIB, &image, &[], b"").unwrap_err();
            assert!(matches!(error, BootError::KernelDoesNotFit { .. }));
        }
    }

    #[test]
    fn initramfs_stays_between_the_kernel_and_the_limit() {
        let room = 16 * MIB;
        let ram = WINDOW_END + room;
        let place = |len: u64| {
            let initramfs = vec![1; len as usize];
            plan(ram, &image(), &initramfs, b"").map(|p| p.initramfs_address)
        };
        assert_eq!(place(0).unwrap(), 0);
        assert_eq!(place(1).unwrap(), ram - PAGE_SIZE);
        assert_eq!(place(room).unwrap(), WINDOW_END);
        assert!(matches!(
            place(room + 1),
            Err(BootError::InitramfsTooLarge { len, max }) if len == room + 1 && max == room
        ));

        // The limit of the kernel is lower than the end of RAM.
        let image = image();
        let plan = plan(4 * GIB, &image, &[1; 0x1000], b"").unwrap();
        assert_eq!(plan.initramfs_address, 2 * GIB - 0x1000);
    }

    #[test]
    fn initramfs_limit_below_the_kernel_is_rejected() {
        for limit in [0u32, 0xffff, LOAD as u32] {
            let mut image = image();
            set(&mut image, INITRD_ADDR_MAX, &limit.to_le_bytes());
            let error = plan(128 * MIB, &image, &[1], b"").unwrap_err();
            assert!(matches!(
                error,
                BootError::InitramfsTooLarge { len: 1, max: 0 }
            ));
        }
    }

    #[test]
    fn command_line_limits() {
        let image = image();
        let check = |line: &[u8]| plan(128 * MIB, &image, &[], line).map(|_| ());
        assert!(check(&[b'a'; 2047]).is_ok());
        assert!(matches!(
            check(&[b'a'; 2048]),
            Err(BootError::CommandLineTooLong {
                len: 2048,
                max: 2047
            })
        ));
        assert!(matches!(check(b"a\0b"), Err(BootError::CommandLineHasZero)));

        // A kernel that claims to accept more does not get more than there is room for.
        assert!(check_command_line(&[b'a'; 0x7_ffff], usize::MAX).is_ok());
        assert!(check_command_line(&[b'a'; 0x8_0000], usize::MAX).is_err());
    }

    fn e820_ranges(map: &AddressMap) -> Vec<(u64, u64, u32)> {
        let number = |bytes: &[u8]| u64::from_le_bytes(bytes.try_into().unwrap());
        let entries = e820(map).unwrap();
        entries
            .iter()
            .map(|e| (number(&e[..8]), number(&e[8..16]), u32_at(e, 16)))
            .collect()
    }

    #[test]
    fn e820_matches_the_layout() {
        let map = AddressMap::direct_boot(4 * GIB, 46).unwrap();
        assert_eq!(
            e820_ranges(&map),
            [
                (0, 640 << 10, 1),
                (640 << 10, 384 << 10, 2),
                (MIB, 3 * GIB - MIB, 1),
                (0xe000_0000, 256 * MIB, 2),
                (0xfec0_0000, 0x1000, 2),
                (0xfed4_0000, 0x6000, 2),
                (0xfee0_0000, 0x10_4000, 2),
                (4 * GIB, GIB, 1),
                (0xfd_0000_0000, 12 * GIB, 2),
            ]
        );
        // The kernel reads the same table from the zero page.
        let image = image();
        let page = plan(4 * GIB, &image, &[], b"").unwrap().zero_page;
        assert_eq!(page[E820_ENTRIES], 9);
        assert_eq!(
            page[E820_TABLE..E820_TABLE + 9 * E820_ENTRY_SIZE],
            *e820(&map).unwrap().as_flattened()
        );
    }

    /// Direct boot has no such region. If there were one, the guest could not use it as RAM.
    #[test]
    fn e820_reserves_an_image_of_firmware() {
        let map = AddressMap::uefi(256 * MIB, 46).unwrap();
        assert!(e820_ranges(&map).contains(&(0xffc0_0000, 4 * MIB, 2)));
    }

    #[test]
    fn more_than_128_memory_ranges_are_rejected() {
        let map = |count: u64| {
            // Gaps keep the ranges apart. The regions that always exist add 2 entries.
            let ram = (0..count).map(|i| Region {
                range: AddressRange::new(GIB + i * 0x2000, 0x1000).unwrap(),
                kind: RegionKind::Ram,
            });
            AddressMap::new(ram).unwrap()
        };
        assert_eq!(e820(&map(126)).unwrap().len(), 128);
        assert!(matches!(
            e820(&map(127)),
            Err(BootError::TooManyMemoryRanges(129))
        ));
    }

    #[test]
    fn a_table_can_fill_its_place() {
        let check = |len| check_table_size(&vec![0; len], 0xf_0000..0x10_0000);
        assert!(check(0x1_0000).is_ok());
        assert!(matches!(
            check(0x1_0001),
            Err(BootError::TablesTooLarge {
                len: 0x1_0001,
                max: 0x1_0000
            })
        ));
    }

    #[test]
    fn page_tables_map_the_first_4_gib_to_itself() {
        let tables = identity_page_tables();
        let entry = |table: u64, index: u64| {
            let offset = (table - PAGE_TABLES + index * 8) as usize;
            u64::from_le_bytes(tables[offset..offset + 8].try_into().unwrap())
        };
        assert!(PAGE_TABLES + tables.len() as u64 <= COMMAND_LINE);
        for address in [0, 0x1234_5678, 0x7fff_ffff, 0xffff_ffff] {
            let mut table = PAGE_TABLES;
            for shift in [39, 30] {
                let e = entry(table, address >> shift & 0x1ff);
                assert_eq!(e & 0xfff, 0b11);
                table = e & !0xfff;
            }
            let e = entry(table, address >> 21 & 0x1ff);
            assert_eq!(e & 0x1f_ffff, 0b1000_0011);
            assert_eq!(e >> 21, address >> 21);
        }
    }
}
