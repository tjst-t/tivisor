//! The PCI root: access to configuration space, and the host bridge (S-E1, S-E2).
//!
//! The guest reaches the same registers through the ports 0xCF8 to 0xCFF and through
//! MMCONFIG. Both ways are translated to an offset in MMCONFIG and share all code after
//! that.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::address_map::PCI_CONFIG;
use crate::bus::{BusEditor, BusError, ConfigChange, Device};
use crate::config_space::{ConfigSpace, Identity};

/// The address register, followed by the data register. The reset control register is
/// at the second port.
pub(crate) const CONFIG_PORTS: u16 = 0xcf8;
pub(crate) const CONFIG_PORTS_LEN: u8 = 8;

/// Number of device numbers on a bus.
const SLOTS: usize = 32;

/// A PCI function as its bus sees it.
///
/// The bus passes only accesses of 1, 2 or 4 bytes that do not cross a multiple of 4.
/// `offset` is less than 4096. Otherwise the rules of [`Device`] apply.
pub trait PciFunction: Send + Sync {
    /// Reads from the configuration space.
    fn config_read(&self, offset: usize, data: &mut [u8]);
    /// Writes to the configuration space.
    #[must_use = "the device needs this change"]
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange>;
}

/// A function that does nothing but follow the rules of its registers.
impl PciFunction for Mutex<ConfigSpace> {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        lock(self).read(offset, data);
    }

    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        lock(self).write(offset, data);
        None
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The device number does not exist or is in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotUnavailable(pub u8);

impl fmt::Display for SlotUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "slot {} of PCI bus 0 is not available", self.0)
    }
}

impl std::error::Error for SlotUnavailable {}

/// PCI bus 0 with the host bridge. There are no other buses.
pub struct PciRoot {
    /// Function 0 of each device. No device has more functions.
    slots: [Option<Arc<dyn PciFunction>>; SLOTS],
}

impl Default for PciRoot {
    fn default() -> Self {
        Self::new()
    }
}

impl PciRoot {
    /// Creates a bus with only the host bridge, which is device 0.
    pub fn new() -> Self {
        let mut slots = [const { None }; SLOTS];
        slots[0] = Some(Arc::new(Mutex::new(host_bridge())) as _);
        Self { slots }
    }

    /// Adds a device with one function. Its slot must stay the same as long as the VM
    /// is configured with this device (S-E1).
    pub fn add(&mut self, slot: u8, function: Arc<dyn PciFunction>) -> Result<(), SlotUnavailable> {
        match self.slots.get_mut(usize::from(slot)) {
            Some(free @ None) => {
                *free = Some(function);
                Ok(())
            }
            _ => Err(SlotUnavailable(slot)),
        }
    }

    /// Makes the configuration space available to the guest, through the ports and
    /// through MMCONFIG. Every VM needs this once, because the ACPI tables describe it.
    pub fn attach(self, editor: &mut BusEditor) -> Result<(), BusError> {
        let root = Arc::new(self);
        let ports = ConfigPorts {
            root: Arc::clone(&root),
            registers: Mutex::default(),
        };
        editor.add_ports(CONFIG_PORTS, CONFIG_PORTS_LEN.into(), Arc::new(ports))?;
        editor.add_mmio(
            PCI_CONFIG.start(),
            PCI_CONFIG.len(),
            Arc::new(Mmconfig(root)),
        )
    }

    /// Finds the function and the register for an offset in MMCONFIG. Nothing is found
    /// where no function exists and for accesses that are not allowed.
    fn find(&self, offset: u64, len: usize) -> Option<(&dyn PciFunction, usize)> {
        let register = (offset & 0xfff) as usize;
        if !matches!(len, 1 | 2 | 4) || register % 4 + len > 4 {
            return None;
        }
        let function = offset >> 12 & 0b111;
        // This includes the bus number, so devices on other buses are not found.
        let slot = usize::try_from(offset >> 15).ok()?;
        if function != 0 {
            return None;
        }
        Some((&**self.slots.get(slot)?.as_ref()?, register))
    }

    fn read(&self, offset: u64, data: &mut [u8]) {
        if let Some((function, register)) = self.find(offset, data.len()) {
            function.config_read(register, data);
        }
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        let (function, register) = self.find(offset, data.len())?;
        function.config_write(register, data)
    }
}

/// The host bridge of the Q35 family, which firmware looks for (S-F2).
fn host_bridge() -> ConfigSpace {
    const COMMAND: usize = 0x04;
    const MEMORY_AND_BUS_MASTER: u16 = 1 << 1 | 1 << 2;
    const PCIEXBAR: usize = 0x60;
    // Bits 1 and 2 are 0 for a size of 256 MiB.
    const ENABLED: u64 = 1 << 0;
    const { assert!(PCI_CONFIG.len() == 256 << 20) };

    let mut space = ConfigSpace::new(&Identity {
        vendor: 0x8086,
        device: 0x29c0,
        class: [0x06, 0x00, 0x00],
        ..Identity::default()
    });
    // Always on, as in the real device.
    space.set(COMMAND, MEMORY_AND_BUS_MASTER.to_le_bytes());
    // The position of MMCONFIG, which is fixed (S-K3).
    space.set(PCIEXBAR, (PCI_CONFIG.start() | ENABLED).to_le_bytes());
    space
}

struct Mmconfig(Arc<PciRoot>);

impl Device for Mmconfig {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        self.0.read(offset, data);
        None
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        self.0.write(offset, data)
    }
}

/// The registers behind the ports, except for the data register.
#[derive(Debug, Default)]
struct PortRegisters {
    address: u32,
    reset_control: u8,
}

impl PortRegisters {
    /// Translates an access to the data register to an offset in MMCONFIG.
    fn data_offset(&self, byte: u64) -> Option<u64> {
        const ENABLE: u32 = 1 << 31;
        const RESERVED: u32 = 0x7f00_0000;
        // Some CPUs use reserved bits for registers after 0xFF. Ignoring these bits
        // would show other registers instead.
        if self.address & (ENABLE | RESERVED) != ENABLE {
            return None;
        }
        let function = u64::from(self.address >> 8 & 0xffff);
        let register = u64::from(self.address & 0xfc);
        Some(function << 12 | register | byte)
    }
}

/// The ports 0xCF8 to 0xCFF.
struct ConfigPorts {
    root: Arc<PciRoot>,
    registers: Mutex<PortRegisters>,
}

// What an access means depends on its offset and its width.
const ADDRESS: (u64, usize) = (0, 4);
const RESET_CONTROL: (u64, usize) = (1, 1);
const DATA: u64 = 4;

impl Device for ConfigPorts {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        let registers = lock(&self.registers);
        match (offset, data.len()) {
            ADDRESS => data.copy_from_slice(&registers.address.to_le_bytes()),
            RESET_CONTROL => data[0] = registers.reset_control,
            (DATA.., _) => {
                let offset = registers.data_offset(offset - DATA)?;
                drop(registers);
                self.root.read(offset, data);
            }
            _ => {}
        }
        None
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        // Bits of the reset control register. The others are reserved.
        const SYSTEM_RESET: u8 = 1 << 1;
        const RESET: u8 = 1 << 2;
        const FULL_RESET: u8 = 1 << 3;

        let mut registers = lock(&self.registers);
        match (offset, data.len()) {
            ADDRESS => registers.address = u32::from_le_bytes(data.try_into().ok()?),
            RESET_CONTROL => {
                registers.reset_control = data[0] & (SYSTEM_RESET | FULL_RESET);
                // Only this bit causes a reset (S-A4).
                return (data[0] & RESET != 0).then_some(ConfigChange::Reset);
            }
            (DATA.., _) => {
                let offset = registers.data_offset(offset - DATA)?;
                drop(registers);
                return self.root.write(offset, data);
            }
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::address_map::AddressMap;
    use crate::bus::{Bus, DeviceBus};

    const SLOT: u8 = 3;
    const DATA_PORT: u16 = 0xcfc;

    /// A device whose registers from 0x40 are all writable, and count up from 0x40.
    fn test_function() -> ConfigSpace {
        let mut space = ConfigSpace::new(&Identity {
            vendor: 0x1234,
            device: 0x5678,
            ..Identity::default()
        });
        space.set(0x40, std::array::from_fn::<u8, 0xc0, _>(|i| i as u8 + 0x40));
        space.make_writable(0x40, [0xff; 0xc0]);
        space
    }

    struct Machine {
        bus: DeviceBus,
        function: Arc<Mutex<ConfigSpace>>,
        _editor: BusEditor,
    }

    impl Machine {
        fn new() -> Self {
            let (bus, mut editor) = DeviceBus::new(AddressMap::direct_boot(2 << 20).unwrap());
            let function = Arc::new(Mutex::new(test_function()));
            let mut root = PciRoot::new();
            root.add(SLOT, Arc::<Mutex<_>>::clone(&function)).unwrap();
            root.attach(&mut editor).unwrap();
            Self {
                bus,
                function,
                _editor: editor,
            }
        }

        fn set_address(&self, address: u32) {
            let result = self.bus.port_write(CONFIG_PORTS, &address.to_le_bytes());
            assert_eq!(result, None);
        }

        fn port_read(&self, port: u16, len: usize) -> Vec<u8> {
            let mut data = vec![0xff; len];
            assert_eq!(self.bus.port_read(port, &mut data), None);
            data
        }

        /// Accesses a register in one of the two ways.
        fn read(&self, way: Way, at: Place, len: usize) -> Vec<u8> {
            match way {
                Way::Ports => {
                    self.set_address(at.port_address());
                    self.port_read(DATA_PORT + (at.register & 3), len)
                }
                Way::Mmconfig => {
                    let mut data = vec![0xff; len];
                    assert_eq!(self.bus.mmio_read(at.mmconfig_address(), &mut data), None);
                    data
                }
            }
        }

        fn write(&self, way: Way, at: Place, data: &[u8]) {
            let result = match way {
                Way::Ports => {
                    self.set_address(at.port_address());
                    self.bus.port_write(DATA_PORT + (at.register & 3), data)
                }
                Way::Mmconfig => self.bus.mmio_write(at.mmconfig_address(), data),
            };
            assert_eq!(result, None);
        }

        fn function(&self) -> ConfigSpace {
            lock(&self.function).clone()
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum Way {
        Ports,
        Mmconfig,
    }
    const WAYS: [Way; 2] = [Way::Ports, Way::Mmconfig];

    #[derive(Debug, Clone, Copy)]
    struct Place {
        bus: u8,
        slot: u8,
        function: u8,
        register: u16,
    }

    impl Place {
        fn port_address(self) -> u32 {
            1 << 31
                | u32::from(self.bus) << 16
                | u32::from(self.slot) << 11
                | u32::from(self.function) << 8
                | u32::from(self.register & 0xfc)
        }

        fn mmconfig_address(self) -> u64 {
            0xe000_0000
                + u64::from(self.bus) * 0x10_0000
                + u64::from(self.slot) * 0x8000
                + u64::from(self.function) * 0x1000
                + u64::from(self.register)
        }
    }

    fn register(register: u16) -> Place {
        Place {
            bus: 0,
            slot: SLOT,
            function: 0,
            register,
        }
    }

    #[test]
    fn the_host_bridge_is_device_0() {
        let machine = Machine::new();
        for way in WAYS {
            let at = |register| Place {
                bus: 0,
                slot: 0,
                function: 0,
                register,
            };
            machine.write(way, at(0x60), &[0; 4]);
            for (register, value) in [
                (0x00, [0x86, 0x80, 0xc0, 0x29]),
                (0x04, [6, 0, 0, 0]),
                (0x08, [0, 0, 0, 6]),
                (0x0c, [0; 4]),
                (0x34, [0; 4]),
                (0x60, [1, 0, 0, 0xe0]),
                (0x64, [0; 4]),
            ] {
                assert_eq!(machine.read(way, at(register), 4), value, "{register:#x}");
            }
        }
    }

    #[test]
    fn both_ways_reach_the_same_registers() {
        for (written, other) in [(Way::Ports, Way::Mmconfig), (Way::Mmconfig, Way::Ports)] {
            let machine = Machine::new();
            let mut expected = test_function();
            for (n, offset) in (0..0x100).enumerate() {
                for len in [1, 2, 4] {
                    if offset % 4 + len > 4 {
                        continue;
                    }
                    let data: Vec<_> = (0..len).map(|i| (n * 7 + i * 31 + len) as u8).collect();
                    let at = register(offset as u16);
                    machine.write(written, at, &data);
                    expected.write(offset, &data);
                    assert_eq!(machine.function(), expected, "{at:?} {len}");
                    let value = machine.read(other, at, len);
                    assert_eq!(value, machine.read(written, at, len), "{at:?} {len}");
                    let mut in_space = vec![0; len];
                    expected.read(offset, &mut in_space);
                    assert_eq!(value, in_space, "{at:?} {len}");
                }
            }
        }
    }

    #[test]
    fn nothing_exists_at_other_places() {
        let machine = Machine::new();
        let before = machine.function();
        for way in WAYS {
            for bus in [0, 1, 0x80, 0xff] {
                for slot in 0..32 {
                    for function in 0..8 {
                        if bus == 0 && function == 0 && [0, SLOT].contains(&slot) {
                            continue;
                        }
                        for register in [0x00, 0x40, 0xfc] {
                            let at = Place {
                                bus,
                                slot,
                                function,
                                register,
                            };
                            machine.write(way, at, &[0; 4]);
                            assert_eq!(machine.read(way, at, 4), [0xff; 4], "{way:?} {at:?}");
                        }
                    }
                }
            }
        }
        // Registers after 0xFF exist only in PCI Express functions.
        for offset in [0x100, 0x140, 0xffc] {
            machine.write(Way::Mmconfig, register(offset), &[0; 4]);
            assert_eq!(
                machine.read(Way::Mmconfig, register(offset), 4),
                [0xff; 4],
                "{offset:#x}"
            );
        }
        assert_eq!(machine.function(), before);
    }

    #[test]
    fn accesses_of_wrong_widths_do_nothing() {
        let machine = Machine::new();
        let before = machine.function();
        for way in WAYS {
            for offset in 0x40..0x48 {
                for len in 0..=9 {
                    let allowed = [1, 2, 4].contains(&len) && usize::from(offset) % 4 + len <= 4;
                    if !allowed {
                        machine.write(way, register(offset), &vec![0; len]);
                        let value = machine.read(way, register(offset), len);
                        assert_eq!(value, vec![0xff; len], "{way:?} {offset:#x} {len}");
                    }
                }
            }
        }
        assert_eq!(machine.function(), before);
    }

    #[test]
    fn the_data_port_needs_a_valid_address() {
        let machine = Machine::new();
        let before = machine.function();
        let valid = register(0x40).port_address();
        for address in [valid & !(1 << 31), 0]
            .into_iter()
            .chain((24..31).map(|bit| valid | 1 << bit))
        {
            machine.set_address(address);
            assert_eq!(machine.bus.port_write(DATA_PORT, &[0; 4]), None);
            assert_eq!(machine.port_read(DATA_PORT, 4), [0xff; 4], "{address:#x}");
            // The register keeps every value.
            assert_eq!(machine.port_read(CONFIG_PORTS, 4), address.to_le_bytes());
        }
        assert_eq!(machine.function(), before);

        // The port selects the byte, not the lowest bits of the address.
        machine.set_address(valid | 0b11);
        assert_eq!(machine.port_read(DATA_PORT + 1, 2), [0x41, 0x42]);
    }

    #[test]
    fn only_whole_accesses_reach_the_address() {
        let machine = Machine::new();
        let address = register(0x40).port_address();
        machine.set_address(address);
        for port in CONFIG_PORTS..CONFIG_PORTS + 4 {
            for len in 1..=8 {
                if (port, len) == (CONFIG_PORTS, 4) || (port, len) == (0xcf9, 1) {
                    continue;
                }
                assert_eq!(machine.bus.port_write(port, &vec![0; len]), None);
                assert_eq!(machine.port_read(port, len), vec![0xff; len], "{port:#x}");
            }
        }
        assert_eq!(machine.port_read(CONFIG_PORTS, 4), address.to_le_bytes());
        assert_eq!(machine.port_read(DATA_PORT, 1), [0x40]);
    }

    #[test]
    fn only_a_byte_with_bit_2_at_port_0xcf9_resets() {
        let machine = Machine::new();
        let address = register(0x40).port_address();
        machine.set_address(address);
        for value in 0..=0xff {
            let change = machine.bus.port_write(0xcf9, &[value]);
            let expected = (value & 4 != 0).then_some(ConfigChange::Reset);
            assert_eq!(change, expected, "{value:#x}");
            assert_eq!(machine.port_read(0xcf9, 1), [value & 0b1010]);
        }
        // Software changes the register in two steps.
        assert_eq!(machine.bus.port_write(0xcf9, &[0x02]), None);
        let value = machine.port_read(0xcf9, 1)[0];
        let change = machine.bus.port_write(0xcf9, &[value | 0x04]);
        assert_eq!(change, Some(ConfigChange::Reset));

        // Other widths and other ports do not reset, and the address is not changed.
        for (port, len) in [(0xcf8, 1), (0xcf8, 2), (0xcf9, 2), (0xcf9, 4), (0xcfa, 1)] {
            let change = machine.bus.port_write(port, &vec![0xff; len]);
            assert_eq!(change, None, "{port:#x} {len}");
        }
        assert_eq!(machine.port_read(CONFIG_PORTS, 4), address.to_le_bytes());
        machine.set_address(0xffff_ffff);
    }

    #[test]
    fn a_slot_holds_one_device() {
        let mut root = PciRoot::new();
        let mut add = |slot| root.add(slot, Arc::new(Mutex::new(test_function())));
        assert_eq!(add(0), Err(SlotUnavailable(0)), "the host bridge");
        assert_eq!(add(31), Ok(()));
        assert_eq!(add(31), Err(SlotUnavailable(31)));
        assert_eq!(add(32), Err(SlotUnavailable(32)));
        assert_eq!(add(255), Err(SlotUnavailable(255)));
    }

    /// Any address and width around both ranges, from a fixed random sequence.
    #[test]
    fn random_accesses_do_not_panic() {
        let machine = Machine::new();
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut resets = 0;
        for _ in 0..500_000 {
            let choice = random();
            let len = random() as usize % 10;
            let mut data = random().to_le_bytes().repeat(2);
            data.truncate(len);
            let port = 0xcf0 + (random() % 0x18) as u16;
            let offset = match choice >> 8 & 3 {
                0 => random() % 0x1000_0010,
                1 => 0x1000_0000 - random() % 0x10,
                // Registers of the devices that exist.
                _ => (random() & 1) * 0x1_8000 + random() % 0x1100,
            };
            let address = 0xe000_0000 - 8 + offset;
            // Half of the addresses for the data port are valid.
            let latch = match choice >> 10 & 1 {
                0 => random() as u32,
                _ => register(random() as u16 & 0xfc).port_address(),
            };
            let mut buffer = data.clone();
            let change = match choice & 7 {
                0 | 1 => machine.bus.port_write(port, &data),
                2 | 3 => machine.bus.port_read(port, &mut buffer),
                4 => machine.bus.mmio_write(address, &data),
                5 | 6 => machine.bus.mmio_read(address, &mut buffer),
                _ => machine.bus.port_write(CONFIG_PORTS, &latch.to_le_bytes()),
            };
            if let Some(change) = change {
                assert_eq!((change, port, len), (ConfigChange::Reset, 0xcf9, 1));
                resets += 1;
            }
        }
        assert!(resets > 0, "the sequence is too short");
        // What must not change is still there, and the device still works.
        let id = machine.read(Way::Ports, register(0), 4);
        assert_eq!(id, [0x34, 0x12, 0x78, 0x56]);
        assert_ne!(machine.function(), test_function(), "nothing was written");
    }
}
