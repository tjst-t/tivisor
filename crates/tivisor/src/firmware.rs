//! Start from UEFI firmware (S-F1 to S-F3, D-13).
//!
//! The vCPUs begin at the reset vector, which is in the image of the firmware, right below 4 GiB.
//! The firmware finds out about the VM through the configuration device (`crate::fw_cfg`) and
//! gives the tables in there to the operating system.
//!
//! The image is untrusted. It only runs as code of the guest, and nothing here looks at it except
//! for its size (`crate::vm::check_firmware`).

pub mod info;

use std::sync::Arc;

use crate::acpi;
use crate::address_map::{self, AddressMap, PciWindows};
use crate::bus::{BusEditor, BusError};
use crate::fw_cfg::{self, FwCfg, Items};
use crate::host::Host;
use crate::lpc;
use crate::machine::MachineError;
use crate::pci::{PciRoot, PciSlot};
use crate::pci_slot::FUNCTIONS;
use crate::range_map::AddressRange;
use crate::restore::VmNotRestored;
use crate::saved::{FirmwareImage, FirmwareState, MAX_VCPUS};
use crate::smbios::{self, Hardware, SystemIdentity};
use crate::uefi_variables::{VariableDevice, Variables};
use crate::vcpu::Vcpu;
use crate::vm::{Vm, VmError};

/// The number of vCPUs at the start. The firmware waits for exactly as many.
const KEY_VCPUS: u16 = 0x0005;
/// The largest number of vCPUs that can ever exist. No vCPU can be added later, so it is the same.
const KEY_MAX_VCPUS: u16 = 0x000f;
const _: () = assert!(MAX_VCPUS <= u16::MAX as usize);

/// Tells the firmware whether to boot from a network interface. Otherwise it would try that when
/// it finds no disk.
const PXE: (&str, &[u8]) = ("opt/org.tianocore/IPv4PXESupport", b"no");

/// From which devices the firmware boots.
const BOOT_ORDER: &str = "bootorder";

/// Tells the firmware where devices are that it cannot find otherwise.
const HARDWARE_INFO: &str = "etc/hardware-info";

/// The content of [`HARDWARE_INFO`]: the kind and the length of an entry, and the address of the
/// registers. The numbers are those of the firmware.
fn hardware_info() -> Vec<u8> {
    const UEFI_VARIABLES: u64 = 2;
    const ENTRY_LEN: u64 = 8;
    let entry = [
        UEFI_VARIABLES,
        ENTRY_LEN,
        address_map::UEFI_VARIABLES.start(),
    ];
    entry
        .iter()
        .flat_map(|number| number.to_le_bytes())
        .collect()
}

/// UEFI firmware from which a VM starts. It is kept to start with the same after each reset.
#[derive(Clone)]
pub struct Firmware {
    /// The image, as `scripts/build-firmware.sh` makes it. It must have [`Self::IMAGE_SIZE`] bytes.
    pub image: Arc<[u8]>,
    /// The PCI slots of the virtio-blk disks from which the firmware tries to boot, in this order.
    /// Each can be here once.
    ///
    /// Programs that the firmware starts can only read these disks through it, so all disks should
    /// be here. If this is empty, the firmware tries all devices in an order of its own.
    pub boot_order: Vec<PciSlot>,
    /// Another process keeps the UEFI variables ([`crate::uefi_variables`]). This needs another kind of
    /// image, and is another machine, which cannot be saved yet. With `None`, the firmware forgets
    /// changed variables at each reset.
    pub variables: Option<Variables>,
}

impl Firmware {
    /// The only possible size of an image, in bytes.
    pub const IMAGE_SIZE: u64 = address_map::FIRMWARE.len();

    /// This image. The firmware chooses the order of the disks itself.
    pub fn new(image: impl Into<Arc<[u8]>>) -> Self {
        Self {
            image: image.into(),
            boot_order: Vec::new(),
            variables: None,
        }
    }

    /// Whether disks can be in all of these slots, and none of them is here twice.
    pub(crate) fn is_possible_order(slots: &[PciSlot]) -> bool {
        let is_new = |(i, slot): (usize, &PciSlot)| !slots[..i].contains(slot);
        let can_exist = |slot: &PciSlot| {
            (1..lpc::SLOT).contains(&slot.device())
                && slot.function().is_none_or(|f| usize::from(f) < FUNCTIONS)
        };
        slots.iter().all(can_exist) && slots.iter().enumerate().all(is_new)
    }

    /// The layout of a VM with `ram` bytes of RAM that starts from firmware on this host. It
    /// fails if there is none, for example if the RAM is too small.
    ///
    /// The layout with [`Self::variables`] has another region, but the same ones for RAM and BARs.
    pub fn address_map(host: &Host, ram: u64) -> Result<AddressMap, MachineError> {
        Ok(AddressMap::uefi(ram, host.uefi_address_bits()?)?)
    }

    /// Where the firmware places BARs in a VM with this layout (S-F4). It uses fewer I/O ports than
    /// [`AddressMap::pci_windows`] has. The guest may use all of those later.
    pub(crate) fn windows_for_bars(map: &AddressMap) -> PciWindows {
        PciWindows {
            ports: AddressRange::constant(0x6000, 0xa000),
            ..map.pci_windows()
        }
    }
}

/// The firmware of a saved VM.
impl From<&FirmwareState> for Firmware {
    fn from(state: &FirmwareState) -> Self {
        Self {
            image: Arc::clone(&state.image.0),
            boot_order: state.boot_order.clone(),
            variables: None,
        }
    }
}

/// The firmware of a VM with the device that it reads. A save needs both.
pub(crate) struct AttachedFirmware {
    firmware: Firmware,
    device: Arc<FwCfg>,
}

impl AttachedFirmware {
    /// Adds the devices that the firmware needs, in their initial state. This comes before all other
    /// PCI devices, so that none of them can take the slot of the bridge. `items` are those of
    /// [`Self::items`].
    pub(crate) fn new(
        firmware: Firmware,
        items: Items,
        vm: &Vm,
        root: &mut PciRoot,
        editor: &mut BusEditor,
    ) -> Result<Self, BusError> {
        root.add_fixed(lpc::SLOT, Arc::new(lpc::bridge()))
            .expect("the bus is still empty");
        let device = FwCfg::attach(editor, vm.ram(), items)?;
        if let Some(variables) = &firmware.variables {
            VariableDevice::attach(editor, vm.ram(), variables.clone())?;
        }
        Ok(Self { firmware, device })
    }

    /// What the firmware can read in a VM with these vCPUs.
    pub(crate) fn items(
        firmware: &Firmware,
        identity: &SystemIdentity,
        vm: &Vm,
        vcpus: &[Vcpu],
    ) -> Result<Items, VmError> {
        let apic_ids: Vec<_> = vcpus.iter().map(Vcpu::id).collect();
        let hardware = Hardware::of(vm, vcpus, identity)?;
        Ok(items(&apic_ids, &hardware, &firmware.boot_order))
    }

    /// Takes the state while all vCPUs are stopped. The bridge is a part of the PCI bus.
    pub(crate) fn state(&self) -> FirmwareState {
        FirmwareState {
            image: FirmwareImage(Arc::clone(&self.firmware.image)),
            boot_order: self.firmware.boot_order.clone(),
            items: self.device.checksums(),
            device: self.device.state(),
        }
    }

    /// Continues with a state, before any vCPU has run. This VM was created with the image and the
    /// order in there.
    pub(crate) fn set_state(&self, state: &FirmwareState) -> Result<(), VmNotRestored> {
        // Names all fields, so that none can be forgotten.
        let FirmwareState {
            image: _,
            boot_order: _,
            items,
            device,
        } = state;
        let same = self.device.check_items(items);
        same.map_err(|item| VmNotRestored::OtherFirmwareItem { item })?;
        self.device.set_state(device)?;
        Ok(())
    }
}

/// What the firmware can read. The order of the files decides their keys, so it must stay.
pub(crate) fn items(apic_ids: &[u32], hardware: &Hardware, boot_order: &[PciSlot]) -> Items {
    let map = hardware.map;
    // `MAX_VCPUS` is smaller.
    let vcpus = (apic_ids.len() as u16).to_le_bytes();
    let mut items = Items::new();
    items.add(KEY_VCPUS, &vcpus);
    items.add(KEY_MAX_VCPUS, &vcpus);
    items.add_file(fw_cfg::E820, &fw_cfg::e820(map));
    for (name, content) in acpi::firmware_files(apic_ids, map) {
        items.add_file(name, &content);
    }
    let (name, content) = PXE;
    items.add_file(name, content);
    if !boot_order.is_empty() {
        items.add_file(BOOT_ORDER, self::boot_order(boot_order).as_bytes());
    }
    for (name, content) in smbios::firmware_files(hardware) {
        items.add_file(name, &content);
    }
    // The last one, so the keys of the others are the same for both machines.
    if map.has_uefi_variables() {
        items.add_file(HARDWARE_INFO, &hardware_info());
    }
    items
}

/// The list of the disks in these PCI slots, in the format of the firmware (S-W4). `HALT` says that
/// it should not use other devices. Nothing but a zero may follow, or the firmware ignores the list.
fn boot_order(slots: &[PciSlot]) -> String {
    let disks = slots
        .iter()
        .map(|slot| match (slot.device(), slot.function()) {
            (device, None) => format!("/pci@i0cf8/scsi@{device:x}/disk@0,0\n"),
            // The disk is device 0 on its bus, and the number 0 of a function is not written.
            (port, Some(0)) => format!("/pci@i0cf8/pci-bridge@{port:x}/scsi@0/disk@0,0\n"),
            (port, Some(function)) => {
                format!("/pci@i0cf8/pci-bridge@{port:x}/scsi@0,{function:x}/disk@0,0\n")
            }
        });
    disks.chain(["HALT\0".into()]).collect()
}

// Miri has no KVM and no shared memory files.
#[cfg(all(test, not(miri)))]
mod tests;
