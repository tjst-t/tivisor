//! The configuration space of a PCI function and the rules for writing to it (S-E2).

/// Size of the space of a conventional PCI function. Functions on bus 0 look like
/// those (S-E1).
const CONVENTIONAL_SIZE: usize = 256;

const VENDOR_ID: usize = 0x00;
const DEVICE_ID: usize = 0x02;
const REVISION: usize = 0x08;
const CLASS: usize = 0x09;
const SUBSYSTEM_VENDOR_ID: usize = 0x2c;
const SUBSYSTEM_ID: usize = 0x2e;
const INTERRUPT_LINE: usize = 0x3c;

/// What a function is. The guest chooses its driver by these values, so they belong to
/// the machine definition (S-G5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Identity {
    /// Vendor ID.
    pub vendor: u16,
    /// Device ID.
    pub device: u16,
    /// Revision ID.
    pub revision: u8,
    /// Base class, subclass and programming interface.
    pub class: [u8; 3],
    /// Vendor ID of the subsystem.
    pub subsystem_vendor: u16,
    /// ID of the subsystem.
    pub subsystem: u16,
}

/// The registers of a function.
///
/// Each bit is read-only, writable, or cleared by writing 1. All bits are read-only
/// until a rule says otherwise. A device that reacts to a write must look at the value
/// of the register after the write, not at the written data. Then accesses of every
/// width have the same effect.
///
/// The methods for the VMM panic if an offset is outside the space. Those for the
/// guest accept everything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSpace {
    values: Box<[u8]>,
    writable: Box<[u8]>,
    cleared_by_ones: Box<[u8]>,
}

impl ConfigSpace {
    /// A conventional function with a header of type 0. It has no BARs, capabilities or
    /// interrupt pin (S-X5). Only the interrupt line is writable.
    pub fn new(identity: &Identity) -> Self {
        let zeros = || vec![0; CONVENTIONAL_SIZE].into_boxed_slice();
        let mut space = Self {
            values: zeros(),
            writable: zeros(),
            cleared_by_ones: zeros(),
        };
        let [base, sub, interface] = identity.class;
        space.set(VENDOR_ID, identity.vendor.to_le_bytes());
        space.set(DEVICE_ID, identity.device.to_le_bytes());
        space.set(REVISION, [identity.revision]);
        space.set(CLASS, [interface, sub, base]);
        space.set(SUBSYSTEM_VENDOR_ID, identity.subsystem_vendor.to_le_bytes());
        space.set(SUBSYSTEM_ID, identity.subsystem.to_le_bytes());
        space.make_writable(INTERRUPT_LINE, [0xff]);
        space
    }

    /// Bytes of a register.
    pub fn get<const N: usize>(&self, offset: usize) -> [u8; N] {
        std::array::from_fn(|i| self.values[offset + i])
    }

    /// Sets bytes of a register, whatever the guest may do with them.
    pub fn set<const N: usize>(&mut self, offset: usize, value: [u8; N]) {
        self.values[offset..offset + N].copy_from_slice(&value);
    }

    /// Lets the guest write the bits that are set in `mask`, and no others of these
    /// bytes.
    pub fn make_writable<const N: usize>(&mut self, offset: usize, mask: [u8; N]) {
        self.writable[offset..offset + N].copy_from_slice(&mask);
    }

    /// Lets the guest clear the bits that are set in `mask` by writing 1 to them, and no
    /// others of these bytes.
    pub fn make_cleared_by_ones<const N: usize>(&mut self, offset: usize, mask: [u8; N]) {
        self.cleared_by_ones[offset..offset + N].copy_from_slice(&mask);
    }

    /// Reads for the guest. Bytes outside the space are left as they are.
    pub fn read(&self, offset: usize, data: &mut [u8]) {
        for (to, from) in data.iter_mut().zip(self.values.iter().skip(offset)) {
            *to = *from;
        }
    }

    /// Writes for the guest, as far as the rules allow it.
    pub fn write(&mut self, offset: usize, data: &[u8]) {
        let rules = self.writable.iter().zip(&self.cleared_by_ones);
        let bytes = self.values.iter_mut().zip(rules).skip(offset);
        for ((value, (writable, cleared_by_ones)), new) in bytes.zip(data) {
            *value = (*value & !writable | new & writable) & !(new & cleared_by_ones);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REGISTER: usize = 0x40;

    /// A function with a register that has bits of every kind.
    fn space() -> ConfigSpace {
        let mut space = ConfigSpace::new(&Identity::default());
        space.set(REGISTER, 0xff00_5aff_u32.to_le_bytes());
        space.make_writable(REGISTER, 0x0000_ff0f_u32.to_le_bytes());
        space.make_cleared_by_ones(REGISTER, 0x0ff0_0000_u32.to_le_bytes());
        space
    }

    fn register(space: &ConfigSpace) -> u32 {
        u32::from_le_bytes(space.get(REGISTER))
    }

    #[test]
    fn the_header_identifies_the_function() {
        let mut space = ConfigSpace::new(&Identity {
            vendor: 0x1122,
            device: 0x3344,
            revision: 0x55,
            class: [0x66, 0x77, 0x88],
            subsystem_vendor: 0x99aa,
            subsystem: 0xbbcc,
        });
        let mut expected = [0; CONVENTIONAL_SIZE];
        expected[..4].copy_from_slice(&[0x22, 0x11, 0x44, 0x33]);
        expected[8..12].copy_from_slice(&[0x55, 0x88, 0x77, 0x66]);
        expected[0x2c..0x30].copy_from_slice(&[0xaa, 0x99, 0xcc, 0xbb]);
        assert_eq!(space.get(0), expected);

        // Only the interrupt line keeps what the guest writes.
        space.write(0, &[0xff; CONVENTIONAL_SIZE]);
        expected[0x3c] = 0xff;
        assert_eq!(space.get(0), expected);
        space.write(0, &[0; CONVENTIONAL_SIZE]);
        expected[0x3c] = 0;
        assert_eq!(space.get(0), expected);
    }

    #[test]
    fn each_bit_follows_its_rule() {
        let mut space = space();
        space.write(REGISTER, &[0; 4]);
        assert_eq!(register(&space), 0xff00_00f0);
        space.write(REGISTER, &[0xff; 4]);
        assert_eq!(register(&space), 0xf000_ffff);
        // A cleared bit does not come back, except by the VMM.
        space.write(REGISTER, &[0; 4]);
        assert_eq!(register(&space), 0xf000_00f0);
        space.set(REGISTER, [0xff; 4]);
        assert_eq!(register(&space), 0xffff_ffff);
    }

    #[test]
    fn a_write_has_the_same_result_in_every_width() {
        for value in [0, 0xffff_ffff, 0x1234_5678, 0x0f0f_a5a5_u32] {
            let data = value.to_le_bytes();
            let mut whole = space();
            whole.write(REGISTER, &data);
            for width in [1, 2] {
                let mut parts = space();
                for (i, part) in data.chunks(width).enumerate() {
                    parts.write(REGISTER + i * width, part);
                }
                assert_eq!(parts, whole, "{value:#x} in parts of {width}");
            }
        }
    }

    #[test]
    fn accesses_outside_the_space_do_nothing() {
        let mut space = space();
        let before = space.clone();
        for offset in [CONVENTIONAL_SIZE, 0xffc, usize::MAX] {
            space.write(offset, &[0xff; 4]);
            let mut data = [0xa5; 4];
            space.read(offset, &mut data);
            assert_eq!(data, [0xa5; 4], "{offset:#x}");
        }
        assert_eq!(space, before);
    }
}
