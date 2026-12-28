//! A root port of PCI Express on bus 0, with one device behind it from the start (S-E1, D-29).

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use crate::bus::ConfigChange;
use crate::config_space::{BridgeWindows, ConfigSpace, Decoding, ExpressKind, Identity};
use crate::pci::{
    DeviceNotRestored, DeviceNotSaved, DeviceState, IoCompletion, PciFunction, Saveable,
    SlowOperations, StopCompletion,
};
use crate::saved::DeviceKind;

/// The port itself. It has only registers. What they mean for the functions behind it is in
/// [`PciRoot`](crate::pci::PciRoot) and in `pci_layout`.
///
/// It does no I/O and sends no interrupts.
pub(crate) struct RootPort(Mutex<ConfigSpace>);

impl RootPort {
    /// `slot` is its device number, and also the number of the port.
    pub(crate) fn new(slot: u8) -> Self {
        // The chip of the host bridge (S-F2) has this port. Drivers look only at the class.
        let mut space = ConfigSpace::bridge(&Identity {
            vendor: 0x8086,
            device: 0x29c1,
            class: [0x06, 0x04, 0x00],
            ..Identity::default()
        });
        space.make_express(ExpressKind::RootPort { number: slot });
        Self(Mutex::new(space))
    }

    fn space(&self) -> MutexGuard<'_, ConfigSpace> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the guest has given this number to the bus behind the port.
    pub(crate) fn leads_to_bus(&self, bus: u8) -> bool {
        self.space().leads_to_bus(bus)
    }

    /// Does what firmware would do. The guest cannot use the VM yet.
    pub(crate) fn configure(&self, bus: u8, windows: BridgeWindows) {
        self.space().set_bridge(bus, windows);
    }
}

impl PciFunction for RootPort {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.space().read(offset, data);
    }

    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.space().write(offset, data)
    }

    fn decoding(&self) -> Decoding {
        self.space().decoding()
    }

    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        io.complete();
    }

    fn stop(&self, stopped: StopCompletion) {
        stopped.complete();
    }

    fn resume(&self, _: &mut SlowOperations) {}

    fn oldest_io(&self) -> Option<Instant> {
        None
    }

    fn saveable(&self) -> Option<&dyn Saveable> {
        Some(self)
    }
}

impl Saveable for RootPort {
    fn config_space(&self) -> &Mutex<ConfigSpace> {
        &self.0
    }

    fn kind(&self) -> Option<DeviceKind> {
        Some(DeviceKind::RootPort)
    }

    fn state(&self) -> Result<DeviceState, DeviceNotSaved> {
        self.0.state()
    }

    fn set_state(&self, state: &DeviceState) -> Result<(), DeviceNotRestored> {
        self.0.set_state(state)
    }
}
