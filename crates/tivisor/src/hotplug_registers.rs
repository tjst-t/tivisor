//! The registers with which the ACPI code of the guest handles devices that come and go (2.2 in
//! `07-hotplug.md`). A VM has them if it has a root port for hotplug.
//!
//! There are four registers of 32 bits, and each bit is for the port in the slot with this number. The
//! guest can write any value at any time, also without the code in the ACPI tables.
//!
//! The lock here is taken after the one of the power management, and nothing else is ever locked after
//! it.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

use crate::bus::{ConfigChange, Device};
use crate::device_state::InvalidState;
use crate::host_work::Wake;
use crate::pci::SLOTS;
use crate::power::{GeneralEvent, PowerManagement};
use crate::root_port::HotplugPortState;

/// The first I/O port. The version of the ACPI tables in the RAM of a restored VM can be older, so the
/// registers must keep their meaning.
pub(crate) const PORT: u16 = 0x640;
pub(crate) const PORTS_LEN: u8 = 16;

// The offsets of the registers.
/// Devices that the guest has to look for. Writing 1 clears a bit.
const CHECK: u64 = 0;
/// Devices that the guest shall give back. Writing 1 clears a bit.
const EJECT: u64 = 4;
/// Devices that are there. Read-only.
const PRESENT: u64 = 8;
/// Writing 1 takes a device away. Reads as 0.
pub(crate) const REMOVE: u64 = 12;

const _: () = assert!(SLOTS == u32::BITS as usize);

const fn bit(slot: u8) -> u32 {
    1 << slot
}

/// The slots of these bits.
pub(crate) fn slots(bits: u32) -> impl Iterator<Item = u8> {
    (0..SLOTS as u8).filter(move |&slot| bits & bit(slot) != 0)
}

/// What all ports for hotplug of a VM have in common.
#[derive(Default)]
pub(crate) struct HotplugRegisters {
    state: Mutex<State>,
    /// Weak, because the bus keeps both.
    power: OnceLock<Weak<PowerManagement>>,
    /// Learns when the guest is ready for the first time.
    control: OnceLock<Weak<dyn Wake>>,
}

/// Each number has one bit for each slot. What the bits mean is in [`HotplugPortState`].
#[derive(Default)]
struct State {
    ports: u32,
    /// There is a device behind the port.
    present: u32,
    check_pending: u32,
    eject_pending: u32,
    is_removing: u32,
    is_kept: u32,
    leaves_boot_order: u32,
    guest_was_ready: bool,
    /// How many devices have come since the start.
    count: u64,
    /// [`Self::count`] when the device behind each port came.
    came: [u64; SLOTS],
}

impl State {
    fn has(&self, slot: u8) -> bool {
        self.present & bit(slot) != 0
    }

    /// Whether the guest has something to do.
    fn is_pending(&self) -> bool {
        self.check_pending | self.eject_pending != 0
    }
}

fn set(bits: &mut u32, slot: u8, value: bool) {
    match value {
        true => *bits |= bit(slot),
        false => *bits &= !bit(slot),
    }
}

impl HotplugRegisters {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds a port, before the VM runs.
    pub(crate) fn add_port(&self, slot: u8, has_device: bool) {
        let mut state = self.lock();
        set(&mut state.ports, slot, true);
        set(&mut state.present, slot, has_device);
    }

    pub(crate) fn has_port(&self, slot: u8) -> bool {
        self.lock().ports & bit(slot) != 0
    }

    /// The slots of the ports.
    pub(crate) fn ports(&self) -> Vec<u8> {
        slots(self.lock().ports).collect()
    }

    /// Lets the guest use its events, before it runs. Only the first call has an effect.
    pub(crate) fn connect(self: &Arc<Self>, power: &Weak<PowerManagement>) {
        if self.power.set(Weak::clone(power)).is_ok()
            && let Some(power) = power.upgrade()
        {
            power.connect_hotplug(Arc::downgrade(self));
        }
    }

    /// The device behind this port is gone, or a new one is there. A device that is gone leaves nothing
    /// that the guest could still do.
    pub(crate) fn change_presence(&self, slot: u8, has_device: bool) {
        let mut state = self.lock();
        set(&mut state.present, slot, has_device);
        if has_device {
            state.count += 1;
            state.came[usize::from(slot)] = state.count;
            return;
        }
        let State {
            check_pending,
            eject_pending,
            is_removing,
            is_kept,
            ..
        } = &mut *state;
        for bits in [check_pending, eject_pending, is_removing, is_kept] {
            set(bits, slot, false);
        }
    }

    /// Asks the guest to look whether there is a new device behind this port. It can be asked again if
    /// it has not found it. Returns false if there is no device.
    ///
    /// As [`Self::ask_for_device`], nobody may call this while the VM is saved.
    pub(crate) fn ask_to_look(&self, slot: u8) -> bool {
        self.notify(|state| {
            let has_device = state.has(slot);
            if has_device {
                set(&mut state.check_pending, slot, true);
            }
            has_device
        })
    }

    /// Asks the guest to give the device behind this port back, which nobody can take back. A guest that
    /// has not allowed the event yet learns it when it does. Returns false if there is no device.
    ///
    /// **Nobody may call this while the VM is saved.** The state of the event and the state of the ports
    /// are saved one after the other, and the saved VM could have only one of them.
    pub(crate) fn ask_for_device(&self, slot: u8) -> bool {
        self.notify(|state| {
            let has_device = state.has(slot);
            if has_device {
                set(&mut state.eject_pending, slot, true);
                set(&mut state.is_removing, slot, true);
                set(&mut state.is_kept, slot, false);
            }
            has_device
        })
    }

    /// Changes the state, and raises the event if that returns true. The guest sees both or nothing.
    fn notify(&self, change: impl FnOnce(&mut State) -> bool) -> bool {
        let change = || change(&mut self.lock());
        match self.power.get().and_then(Weak::upgrade) {
            Some(power) => power.raise_if(GeneralEvent::Hotplug, change),
            None => change(),
        }
    }

    /// `control` learns when the guest is ready for the first time.
    pub(crate) fn wake_when_ready(&self, control: &Weak<dyn Wake>) {
        // A VM has only one control thread.
        let _ = self.control.set(Weak::clone(control));
    }

    /// The guest allows the event now. Returns whether it has something to do. This can be called with
    /// the lock of the power management.
    ///
    /// Only the first call wakes the control thread. So a guest that repeats it makes no work for others.
    pub(crate) fn guest_is_ready(&self) -> bool {
        let mut state = self.lock();
        let was_ready = std::mem::replace(&mut state.guest_was_ready, true);
        let is_pending = state.is_pending();
        drop(state);
        if !was_ready && let Some(control) = self.control.get().and_then(Weak::upgrade) {
            control.wake();
        }
        is_pending
    }

    /// The disk behind this port was there from the start and is gone. The firmware of this VM still has the
    /// port in its boot order, and that of the next one does not.
    pub(crate) fn leave_boot_order(&self, slot: u8) {
        set(&mut self.lock().leaves_boot_order, slot, true);
    }

    /// Whether the guest has ever allowed the event in this VM.
    pub(crate) fn guest_was_ready(&self) -> bool {
        self.lock().guest_was_ready
    }

    /// Those of these slots that still have the device that was there when [`State::count`] was `seen`.
    /// Only the control thread changes that, so for this thread it stays true.
    pub(crate) fn still_there(&self, slots: u32, seen: u64) -> u32 {
        let state = self.lock();
        let is_same = |&slot: &u8| state.came[usize::from(slot)] <= seen;
        self::slots(slots & state.present)
            .filter(is_same)
            .fold(0, |bits, slot| bits | bit(slot))
    }

    /// The state for saving the port in this slot.
    pub(crate) fn port_state(&self, slot: u8) -> HotplugPortState {
        // Names all fields, so that none can be forgotten. Numbers of devices are only compared within
        // one VM, and no vCPU waits during a save.
        let State {
            ports: _,
            present: _,
            check_pending,
            eject_pending,
            is_removing,
            is_kept,
            leaves_boot_order,
            guest_was_ready,
            count: _,
            came: _,
        } = *self.lock();
        let is_set = |bits: u32| bits & bit(slot) != 0;
        HotplugPortState {
            check_pending: is_set(check_pending),
            eject_pending: is_set(eject_pending),
            is_removing: is_set(is_removing),
            is_kept: is_set(is_kept),
            leaves_boot_order: is_set(leaves_boot_order),
            guest_was_ready,
        }
    }

    /// Continues with a state, before any vCPU has run. The power management has its own part of it, with
    /// the event that the guest has not handled yet.
    pub(crate) fn set_port_state(
        &self,
        slot: u8,
        port: &HotplugPortState,
    ) -> Result<(), InvalidState> {
        let mut state = self.lock();
        port.check(state.has(slot)).map_err(|item| InvalidState {
            device: "root port for hotplug",
            item,
        })?;
        // Names all fields, so that none can be forgotten.
        let &HotplugPortState {
            check_pending,
            eject_pending,
            is_removing,
            is_kept,
            leaves_boot_order,
            guest_was_ready,
        } = port;
        set(&mut state.check_pending, slot, check_pending);
        set(&mut state.eject_pending, slot, eject_pending);
        set(&mut state.is_removing, slot, is_removing);
        set(&mut state.is_kept, slot, is_kept);
        set(&mut state.leaves_boot_order, slot, leaves_boot_order);
        // The same for all ports.
        state.guest_was_ready = guest_was_ready;
        Ok(())
    }
}

/// The registers are used in accesses of 32 bits. Others read as 0 and change nothing.
impl Device for HotplugRegisters {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        data.fill(0);
        if let Ok(data) = <&mut [u8; 4]>::try_from(data) {
            let state = self.lock();
            let value = match offset {
                CHECK => state.check_pending,
                EJECT => state.eject_pending,
                PRESENT => state.present,
                _ => 0,
            };
            *data = value.to_le_bytes();
        }
        None
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        let value = u32::from_le_bytes(data.try_into().ok()?);
        let mut state = self.lock();
        match offset {
            CHECK => state.check_pending &= !value,
            EJECT => state.eject_pending &= !value,
            // Whoever the guest is, it can give back only what is there. The control thread looks again.
            REMOVE => {
                let slots = value & state.present;
                let seen = state.count;
                return (slots != 0).then_some(ConfigChange::Eject { slots, seen });
            }
            _ => {}
        }
        None
    }
}

// Miri has no KVM.
#[cfg(all(test, not(miri)))]
mod tests;
