//! Names the places of PCI functions (S-E1).

use std::fmt;

use crate::pci::SLOTS;
use crate::saved::format::{Item, ItemError, Layout, Reader};

/// The most functions that a device can have.
pub(crate) const FUNCTIONS: usize = 8;

/// Where a PCI function is: on bus 0, or behind a root port.
///
/// This belongs to the configuration of the VM. The guest cannot change it, unlike the numbers of
/// the buses behind the root ports. A function behind a port comes after the port in the order.
///
/// The text is only the number of the slot for a function on bus 0, which is always the only one of
/// its device.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PciSlot {
    device: u8,
    /// Its number behind the root port that is in the slot.
    function: Option<u8>,
}

impl PciSlot {
    /// The device with this number on bus 0.
    pub const fn on_bus_0(device: u8) -> Self {
        Self {
            device,
            function: None,
        }
    }

    /// A function of the device behind the root port with this device number on bus 0.
    pub const fn behind_port(port: u8, function: u8) -> Self {
        Self {
            device: port,
            function: Some(function),
        }
    }

    /// The device number on bus 0: that of the function, or of the root port before it.
    pub const fn device(self) -> u8 {
        self.device
    }

    /// The number of the function behind a root port. `None` on bus 0.
    pub const fn function(self) -> Option<u8> {
        self.function
    }

    /// Whether everything that `other` does to RAM passes through this function: it is the same
    /// one, or this is the root port before it.
    pub(crate) fn includes(self, other: Self) -> bool {
        self == other || self == Self::on_bus_0(other.device)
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
        write!(f, "{}", self.device)?;
        if let Some(function) = self.function {
            write!(f, " (function {function} behind the root port)")?;
        }
        Ok(())
    }
}

/// The same text, because some errors have a list of these.
impl fmt::Debug for PciSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// One byte for a function on bus 0. Behind a root port, bit 7 of it is set, and another byte with
/// the number of the function follows.
impl Item<ItemError> for PciSlot {
    const MIN_LEN: usize = 1;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), ItemError> {
        let Self { device, function } = *self;
        let in_range = usize::from(device) < SLOTS
            && function.is_none_or(|function| usize::from(function) < FUNCTIONS);
        if !in_range {
            return Err(ItemError::Value("the slot of a device"));
        }
        out.push(device | u8::from(function.is_some()) << 7);
        out.extend(function);
        Ok(())
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, ItemError> {
        let [first] = input.array()?;
        let behind_port = first & 1 << 7 != 0;
        let slot = Self {
            device: first & !(1 << 7),
            function: if behind_port {
                let [function] = input.array()?;
                Some(function)
            } else {
                None
            },
        };
        // The same rules as for a write.
        slot.write(&mut Vec::new())?;
        Ok(slot)
    }

    fn layout(layout: &mut Layout) -> String {
        let lines = [
            "PciSlot: u8, the number of the device on bus 0, plus 128 behind a root port",
            "PciSlot behind a root port: then u8, the number of the function",
        ];
        layout.add("PciSlot", lines.map(String::from).to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::saved::format::read_all;

    #[test]
    fn the_order_and_the_texts_are_those_of_the_configuration() {
        let slots = [
            PciSlot::on_bus_0(1),
            PciSlot::on_bus_0(2),
            PciSlot::behind_port(2, 0),
            PciSlot::behind_port(2, 7),
            PciSlot::on_bus_0(3),
        ];
        assert!(slots.is_sorted_by(|a, b| a < b));
        assert_eq!(slots[1].to_string(), "2");
        let text = "2 (function 7 behind the root port)";
        assert_eq!(slots[3].to_string(), text);
        assert!(slots[1] == 2.into() && slots[2] != 2.into());
    }

    #[test]
    fn a_port_includes_what_is_behind_it() {
        let port = PciSlot::on_bus_0(2);
        let [first, second] = [0, 1].map(|function| PciSlot::behind_port(2, function));
        for (one, other, expected) in [
            (port, port, true),
            (port, first, true),
            (port, second, true),
            (first, port, false),
            (first, first, true),
            (first, second, false),
            (port, PciSlot::behind_port(3, 0), false),
            (port, PciSlot::on_bus_0(3), false),
        ] {
            assert_eq!(one.includes(other), expected, "{one} {other}");
        }
    }

    /// A new kind of place could only use values that older versions refuse.
    #[test]
    fn all_other_bytes_are_refused() {
        let mut accepted = 0;
        for first in 0..=u8::MAX {
            let is_possible = usize::from(first & 0x7f) < SLOTS;
            let one = read_all::<PciSlot>(&[first], 0);
            assert_eq!(one.is_ok(), is_possible && first < 0x80, "{first:#x}");
            for second in 0..=u8::MAX {
                let two = read_all::<PciSlot>(&[first, second], 0);
                let expected = is_possible && first >= 0x80 && usize::from(second) < FUNCTIONS;
                assert_eq!(two.is_ok(), expected, "{first:#x} {second:#x}");
                accepted += u32::from(two.is_ok());
            }
        }
        assert_eq!(accepted, 32 * 8);
    }

    /// The format of a VM without root ports is the same as before there were any.
    #[test]
    fn only_slots_behind_a_port_need_a_second_byte() {
        for (slot, bytes) in [
            (PciSlot::on_bus_0(0), &[0][..]),
            (PciSlot::on_bus_0(31), &[31]),
            (PciSlot::behind_port(3, 0), &[0x83, 0]),
            (PciSlot::behind_port(31, 7), &[0x9f, 7]),
        ] {
            let mut out = Vec::new();
            slot.write(&mut out).unwrap();
            assert_eq!(out, bytes);
            assert_eq!(read_all::<PciSlot>(bytes, 0), Ok(slot));
        }
        for bytes in [&[32][..], &[0x7f], &[0xa0, 0], &[0x83, 8], &[0x83, 0xff]] {
            let expected = Err(ItemError::Value("the slot of a device"));
            assert_eq!(read_all::<PciSlot>(bytes, 0), expected, "{bytes:x?}");
        }
        assert_eq!(read_all::<PciSlot>(&[0x83], 0), Err(ItemError::Truncated));
        for slot in [PciSlot::on_bus_0(32), PciSlot::behind_port(1, 8)] {
            assert!(slot.write(&mut Vec::new()).is_err());
        }
    }
}
