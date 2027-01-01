//! A driver for a disk of a whole machine. It uses the registers of the device from a thread of the test,
//! because the guests of these tests have no driver.

use super::*;
use crate::pci::PciFunction;

/// Requests with a number each, of one sector. This keeps neither the device nor the RAM.
pub(crate) struct OutsideDriver {
    function: Weak<dyn PciFunction>,
    memory: Weak<GuestMemory>,
    /// How many were offered.
    offered: u16,
}

impl OutsideDriver {
    /// The most requests.
    const COUNT: u16 = 16;
    const DESCRIPTORS: u64 = 0x10_0000;
    const AVAILABLE: u64 = 0x10_1000;
    const USED: u64 = 0x10_2000;
    const DATA: u64 = 0x11_0000;

    /// Starts the device. `port` is the one in front of it, and `ask` passes a change to the control
    /// thread, as a vCPU does.
    pub(crate) fn new(
        port: &dyn PciFunction,
        function: &Arc<dyn PciFunction>,
        memory: Arc<GuestMemory>,
        ask: impl Fn(ConfigChange),
    ) -> Self {
        for function in [port, &**function] {
            let command = (MEMORY | BUS_MASTER) as u8;
            function.config_write(COMMAND.into(), &[command]).map(&ask);
        }
        memory.guest_write(Self::DESCRIPTORS, &[0; 0x3000]);
        let write = |at, data: &[u8]| {
            function.bar_write(pci::BAR, at, data).map(&ask);
        };
        let status = |status: u8| write(common::STATUS, &[status]);
        status(ACKNOWLEDGE | DRIVER);
        for (half, value) in [(0u32, 0u32), (1, (VERSION_1 >> 32) as u32)] {
            write(common::DRIVER_FEATURE_SELECT, &half.to_le_bytes());
            write(common::DRIVER_FEATURE, &value.to_le_bytes());
        }
        status(ACKNOWLEDGE | DRIVER | FEATURES_OK);
        write(common::QUEUE_SELECT, &[0; 2]);
        write(common::QUEUE_SIZE, &(Self::COUNT * 4).to_le_bytes());
        for (field, address) in [
            (common::QUEUE_DESCRIPTORS, Self::DESCRIPTORS),
            (common::QUEUE_AVAILABLE, Self::AVAILABLE),
            (common::QUEUE_USED, Self::USED),
        ] {
            write(field, &(address as u32).to_le_bytes());
            write(field + 4, &[0; 4]);
        }
        write(common::QUEUE_ENABLE, &1u16.to_le_bytes());
        status(ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);
        Self {
            function: Arc::downgrade(function),
            memory: Arc::downgrade(&memory),
            offered: 0,
        }
    }

    /// Begins to write one sector. Returns the number of the request.
    pub(crate) fn write(&mut self) -> u16 {
        let n = self.offered;
        assert!(n < Self::COUNT);
        let header = Self::DATA + u64::from(n) * 0x1000;
        let memory = self.memory.upgrade().expect("there is a VM");
        let request = u128::from(WRITE) | u128::from(n) << 64;
        memory.guest_write(header, &request.to_le_bytes());
        memory.guest_write(header + 0x100, &[0xaa]);
        memory.guest_write(header + 0x200, &[n as u8 + 1; 512]);
        let first = n * 3;
        // Each part continues with the next one, and the device writes the last one.
        for (i, (at, len, flags)) in
            (first..).zip([(0u64, 16u64, 1u64), (0x200, 512, 1), (0x100, 1, 2)])
        {
            let next = u64::from(i + 1) << 48;
            let numbers = [header + at, len | flags << 32 | next];
            let place = Self::DESCRIPTORS + u64::from(i) * 16;
            memory.guest_write(place, &numbers.map(u64::to_le_bytes).concat());
        }
        let slot = Self::AVAILABLE + 4 + u64::from(n) * 2;
        memory.guest_store_u16(slot, first);
        self.offered += 1;
        memory.guest_store_u16(Self::AVAILABLE + 2, self.offered);
        let function = self.function.upgrade().expect("there is a device");
        function.bar_write(pci::BAR, pci::NOTIFY, &[0; 2]);
        n
    }

    /// `None` as long as the request goes on.
    pub(crate) fn status(&self, n: u16) -> Option<u8> {
        let mut status = [0];
        let place = Self::DATA + u64::from(n) * 0x1000 + 0x100;
        let memory = self.memory.upgrade().expect("there is a VM");
        memory.read(place, &mut status).unwrap();
        (status != [0xaa]).then_some(status[0])
    }

    /// Resets the device, as a guest does that gives up.
    pub(crate) fn reset(&self, ask: impl Fn(ConfigChange)) {
        let function = self.function.upgrade().expect("there is a device");
        function.bar_write(pci::BAR, common::STATUS, &[0]).map(ask);
    }
}
