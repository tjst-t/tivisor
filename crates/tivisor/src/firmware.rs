//! Start from UEFI firmware (S-F1 to S-F3, D-13).
//!
//! The vCPUs begin at the reset vector, which is in the image of the firmware, right below 4 GiB.
//! The firmware finds out about the VM through the configuration device ([`crate::fw_cfg`]) and
//! gives the tables in there to the operating system.
//!
//! The image is untrusted. It only runs as code of the guest, and nothing here looks at it except
//! for its size ([`crate::vm::check_firmware`]).

use std::sync::Arc;

use crate::acpi;
use crate::address_map::AddressMap;
use crate::bus::{BusEditor, BusError};
use crate::fw_cfg::{self, FwCfg, Items};
use crate::host::Host;
use crate::lpc;
use crate::machine::MachineError;
use crate::pci::PciRoot;
use crate::saved::MAX_VCPUS;
use crate::vcpu::Vcpu;
use crate::vm::Vm;

/// The number of vCPUs at the start. The firmware waits for exactly as many.
const KEY_VCPUS: u16 = 0x0005;
/// The largest number of vCPUs that can ever exist. No vCPU can be added later, so it is the same.
const KEY_MAX_VCPUS: u16 = 0x000f;
const _: () = assert!(MAX_VCPUS <= u16::MAX as usize);

/// Tells the firmware whether to boot from a network interface. Otherwise it would try that when
/// it finds no disk.
const PXE: (&str, &[u8]) = ("opt/org.tianocore/IPv4PXESupport", b"no");

/// UEFI firmware from which a VM starts. It is kept to start with the same after each reset.
pub struct Firmware {
    /// The image, as `scripts/build-firmware.sh` makes it. It must have 4 MiB.
    pub image: Vec<u8>,
}

impl Firmware {
    /// This image.
    pub fn new(image: Vec<u8>) -> Self {
        Self { image }
    }

    /// The layout of a VM with `ram` bytes of RAM that starts from firmware on this host. It
    /// fails if there is none, for example if the RAM is too small.
    pub fn address_map(host: &Host, ram: u64) -> Result<AddressMap, MachineError> {
        Ok(AddressMap::uefi(ram, host.uefi_address_bits()?)?)
    }
}

/// Adds the devices that the firmware needs, in their initial state. This comes before all other
/// PCI devices, so that none of them can take the slot of the bridge.
pub(crate) fn attach(
    vm: &Vm,
    vcpus: &[Vcpu],
    root: &mut PciRoot,
    editor: &mut BusEditor,
) -> Result<(), BusError> {
    root.add(lpc::SLOT, Arc::new(lpc::bridge()))
        .expect("the bus is still empty");
    let apic_ids: Vec<_> = vcpus.iter().map(Vcpu::id).collect();
    FwCfg::attach(editor, vm.ram(), items(&apic_ids, vm.address_map()))?;
    Ok(())
}

/// What the firmware can read. The order of the files decides their keys, so it must stay.
fn items(apic_ids: &[u32], map: &AddressMap) -> Items {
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
    items
}

// Miri has no KVM and no shared memory files.
#[cfg(all(test, not(miri)))]
mod tests;
