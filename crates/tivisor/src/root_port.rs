//! The root ports of PCI Express on bus 0 (S-E1, D-29). Behind one kind is one device from the start.
//! Behind the other, a device can come and go while the VM runs (S-H1, S-H3).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use crate::bus::ConfigChange;
use crate::config_space::{BridgeWindows, ConfigSpace, Decoding, ExpressKind, Identity};
use crate::hotplug_registers::HotplugRegisters;
use crate::pci::{
    DeviceNotRestored, DeviceNotSaved, DeviceState, IoCompletion, PciFunction, Saveable,
    SlowOperations, StopCompletion,
};
use crate::saved::DeviceKind;
use crate::saved::format::record;

/// The port itself. It has only registers. What they mean for the functions behind it is in
/// [`PciRoot`](crate::pci::PciRoot) and in `pci_layout`.
///
/// It does no I/O and sends no interrupts.
pub(crate) struct RootPort {
    space: Mutex<ConfigSpace>,
    /// Only a port for hotplug has this.
    hotplug: Option<Hotplug>,
}

struct Hotplug {
    slot: u8,
    /// All ports for hotplug of a VM share this. It has everything that this one remembers.
    registers: Arc<HotplugRegisters>,
}

/// What a port for hotplug remembers besides its registers (7.1 in `07-hotplug.md`).
///
/// A new VM has only `false`, and so has the next one after each reset. `Self::check` knows which values
/// can be together.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HotplugPortState {
    /// The guest has not handled yet that a device came. Only while it is there.
    pub check_pending: bool,
    /// The guest has not handled yet that it shall give the device back. Only while `is_removing`.
    pub eject_pending: bool,
    /// Somebody has asked the guest to give the device back, and it is still there. Nobody can take that
    /// request back. The next VM after a reset does not get the device, unless `is_kept`.
    pub is_removing: bool,
    /// The next VM after a reset gets the device all the same. Only while `is_removing`, because the guest
    /// can still answer the request.
    pub is_kept: bool,
    /// The disk from the start of the VM is gone, and the boot order of this VM still names its place. That
    /// of the next VM does not, whether another disk is there by then or not.
    pub leaves_boot_order: bool,
    /// The guest has allowed the event for hotplug at least once. This is the same for all ports of a
    /// VM.
    pub guest_was_ready: bool,
}

record!(HotplugPortState {
    check_pending: bool,
    eject_pending: bool,
    is_removing: bool,
    is_kept: bool,
    leaves_boot_order: bool,
    guest_was_ready: bool,
});

impl HotplugPortState {
    /// Finds values that cannot be together. `has_device` tells whether a device is behind the port.
    pub(crate) fn check(&self, has_device: bool) -> Result<(), &'static str> {
        // Names all fields, so that none can be forgotten.
        let &Self {
            check_pending,
            eject_pending,
            is_removing,
            is_kept,
            // This is about a disk that is gone, and another device can be there.
            leaves_boot_order: _,
            // Only all ports together can be wrong.
            guest_was_ready: _,
        } = self;
        if !has_device && (check_pending || eject_pending || is_removing || is_kept) {
            return Err("a request to the guest about a device that is not there");
        }
        if !is_removing && (eject_pending || is_kept) {
            return Err("a part of a request to give a device back, without the request");
        }
        Ok(())
    }
}

impl RootPort {
    /// `slot` is its device number, and also the number of the port.
    pub(crate) fn new(slot: u8) -> Self {
        Self {
            space: Mutex::new(Self::registers(ExpressKind::RootPort { number: slot })),
            hotplug: None,
        }
    }

    /// As [`Self::new`], but devices can come and go behind it. `has_device` tells whether one is there
    /// from the start.
    pub(crate) fn for_hotplug(
        slot: u8,
        has_device: bool,
        registers: Arc<HotplugRegisters>,
    ) -> Self {
        let mut space = Self::registers(ExpressKind::HotplugPort { number: slot });
        space.set_present(has_device);
        Self {
            space: Mutex::new(space),
            hotplug: Some(Hotplug { slot, registers }),
        }
    }

    fn registers(kind: ExpressKind) -> ConfigSpace {
        // The chip of the host bridge (S-F2) has this port. Drivers look only at the class.
        let mut space = ConfigSpace::bridge(&Identity {
            vendor: 0x8086,
            device: 0x29c1,
            class: [0x06, 0x04, 0x00],
            ..Identity::default()
        });
        space.make_express(kind);
        space
    }

    /// Whether devices can come and go behind it.
    pub(crate) fn is_for_hotplug(&self) -> bool {
        self.hotplug.is_some()
    }

    /// Shows the guest in the registers of this port that a device has come, or has gone. Only for a port
    /// for hotplug.
    pub(crate) fn change_presence(&self, has_device: bool) {
        let mut space = self.space();
        space.set_present(has_device);
        space.note_change_of_presence();
    }

    pub(crate) fn space(&self) -> MutexGuard<'_, ConfigSpace> {
        lock(&self.space)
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
        &self.space
    }

    fn kind(&self) -> Option<DeviceKind> {
        Some(match self.is_for_hotplug() {
            false => DeviceKind::RootPort,
            true => DeviceKind::HotplugPort,
        })
    }

    fn state(&self) -> Result<DeviceState, DeviceNotSaved> {
        Ok(match &self.hotplug {
            None => DeviceState::Empty,
            Some(Hotplug { slot, registers }) => {
                DeviceState::HotplugPort(registers.port_state(*slot))
            }
        })
    }

    fn set_state(&self, state: &DeviceState) -> Result<(), DeviceNotRestored> {
        match (&self.hotplug, state) {
            (None, DeviceState::Empty) => {}
            (Some(Hotplug { slot, registers }), DeviceState::HotplugPort(state)) => {
                registers.set_port_state(*slot, state)?;
            }
            _ => return Err(DeviceNotRestored::OtherKind),
        }
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
