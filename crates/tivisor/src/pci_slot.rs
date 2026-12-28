//! Names the places of PCI functions (S-E1).

use std::fmt;

use crate::saved::format::{Item, ItemError, Reader};

/// Where a PCI function is on bus 0. The text is only the number of the slot.
///
/// This belongs to the configuration of the VM. The guest cannot change it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PciSlot {
    device: u8,
}

impl PciSlot {
    /// The device with this number on bus 0.
    pub const fn on_bus_0(device: u8) -> Self {
        Self { device }
    }

    /// The device number on bus 0.
    pub const fn device(self) -> u8 {
        self.device
    }
}

/// A place on bus 0.
impl From<u8> for PciSlot {
    fn from(device: u8) -> Self {
        Self::on_bus_0(device)
    }
}

impl fmt::Display for PciSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.device, f)
    }
}

/// The same text, because some errors have a list of these.
impl fmt::Debug for PciSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Only the number. Whoever reads it has to check that it is possible.
impl Item<ItemError> for PciSlot {
    const MIN_LEN: usize = 1;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), ItemError> {
        out.push(self.device);
        Ok(())
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, ItemError> {
        let [device] = input.array()?;
        Ok(Self::on_bus_0(device))
    }
}
