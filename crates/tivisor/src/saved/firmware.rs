//! What a VM with UEFI firmware has in addition (S-F1, S-F3).

use std::fmt;
use std::sync::Arc;

use super::format::{Item, ItemError, Layout, Reader, record};
use crate::firmware::Firmware;
use crate::fw_cfg::{FwCfgState, ItemChecksum};
use crate::pci::{MAX_FUNCTIONS, PciSlot};

/// The most items that the configuration device of a saved VM can have. There are 12 now.
const MAX_ITEMS: usize = 64;

/// The firmware of a saved VM. Its variables are in the RAM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirmwareState {
    /// The image, with which the VM also starts after its next reset. So the restore needs no other
    /// file, and the VM never gets another firmware without a new start.
    pub image: FirmwareImage,
    /// [`Firmware::boot_order`].
    pub boot_order: Vec<PciSlot>,
    /// What the guest can read from the configuration device, in the order of the keys. The restored
    /// VM creates the items again, and must get the same.
    pub items: Vec<ItemChecksum>,
    /// The registers of this device.
    pub device: FwCfgState,
}

record!(FirmwareState {
    image: FirmwareImage,
    boot_order: Vec<PciSlot> [MAX_FUNCTIONS],
    items: Vec<ItemChecksum> [MAX_ITEMS],
    device: FwCfgState,
} check FirmwareState::check);

impl FirmwareState {
    fn check(&self) -> Result<(), &'static str> {
        if !Firmware::is_possible_order(&self.boot_order) {
            return Err("the slots from which the firmware boots");
        }
        if !self.items.is_sorted_by(|a, b| a.key < b.key) {
            return Err("the order of the items for the firmware");
        }
        Ok(())
    }
}

/// The image of the firmware. In the data, it is as long as every image, so there is no length.
#[derive(Clone, PartialEq, Eq)]
pub struct FirmwareImage(pub Arc<[u8]>);

impl fmt::Debug for FirmwareImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FirmwareImage({} bytes)", self.0.len())
    }
}

impl Item<ItemError> for FirmwareImage {
    const MIN_LEN: usize = Firmware::IMAGE_SIZE as usize;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), ItemError> {
        if self.0.len() != Self::MIN_LEN {
            return Err("the size of the image of the firmware".into());
        }
        out.extend(&*self.0);
        Ok(())
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, ItemError> {
        Ok(Self(input.bytes(Self::MIN_LEN)?.into()))
    }

    fn layout(_: &mut Layout) -> String {
        format!("{} bytes", Self::MIN_LEN)
    }
}
