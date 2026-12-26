//! What a saved VM keeps of a network interface (S-N2, S-N4, S-N5, S-N7).
//!
//! The address, the MTU and the link are in the saved device configuration, so they are not
//! repeated here. A frame that the device has read, but that has found no buffer of the guest, is
//! not saved: networks lose frames, and whoever needs this one sends it again. Nothing here
//! changes the tap.

use std::sync::atomic::Ordering;

use super::super::{COMMON_FEATURES, RegistersState};
use super::{
    CONFIG_LEN, CONFIG_MTU, CONFIG_PAIRS, CONFIG_STATUS, LINK_IS_UP, Nic, Offloads, feature,
    guest_offloads, is_up,
};
use crate::device_state::InvalidState;
use crate::pci::DeviceNotRestored;
use crate::saved::format::record;

/// The state of a network interface that is neither in the registers, nor in the queues, nor in
/// RAM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NicState {
    /// Whether the guest gets frames whose checksum is not complete. This and the next two are
    /// what the driver has last chosen, at the start of the device or with a command.
    pub checksum: bool,
    /// Whether it gets TCP segments over IPv4 that are not divided.
    pub tcp4: bool,
    /// The same for IPv6.
    pub tcp6: bool,
    /// How many pairs of queues the driver uses. Only 1 is possible until now.
    pub queue_pairs: u16,
}

record!(NicState {
    checksum: bool,
    tcp4: bool,
    tcp6: bool,
    queue_pairs: u16,
});

/// For errors.
const DEVICE: &str = "network interface";

impl NicState {
    pub(super) fn new(offloads: Offloads) -> Self {
        let Offloads {
            checksum,
            tcp4,
            tcp6,
        } = offloads;
        Self {
            checksum,
            tcp4,
            tcp6,
            queue_pairs: 1,
        }
    }

    pub(super) fn offloads(&self) -> Offloads {
        Offloads {
            checksum: self.checksum,
            tcp4: self.tcp4,
            tcp6: self.tcp6,
        }
    }
}

/// The link of a saved VM, for the interface of the new one.
#[derive(Debug, Clone, Copy)]
pub(in crate::virtio) struct RestoredLink {
    is_up: bool,
    /// How often the link of the interface had changed when the device got its state.
    changes: u64,
}

fn number(config: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([config[at], config[at + 1]])
}

impl Nic {
    /// Whether this is the interface that the guest knows, and whether the tap can be used. The
    /// guest has already read the properties and does not ask again, so they must be the same.
    ///
    /// The name of the tap and its content can be different.
    pub(super) fn check_state(
        &self,
        registers: &RegistersState,
        state: &NicState,
    ) -> Result<(), DeviceNotRestored> {
        // Names all fields, so that none can be forgotten.
        let NicState {
            checksum: _,
            tcp4: _,
            tcp6: _,
            queue_pairs,
        } = *state;
        let config = &registers.config[..];
        let has_len = (
            config.len() == CONFIG_LEN,
            "the size of the device configuration",
        );
        InvalidState::check(DEVICE, &[has_len])?;

        let options = &self.0.options;
        let same = |property, saved: &dyn ToString, new: &dyn ToString| {
            DeviceNotRestored::check_same(DEVICE, property, saved.to_string(), new.to_string())
        };
        let address = |mac: &[u8]| {
            let bytes: Vec<_> = mac.iter().map(|byte| format!("{byte:02x}")).collect();
            bytes.join(":")
        };
        let saved_address = address(&config[..CONFIG_STATUS]);
        same("the MAC address", &saved_address, &address(&options.mac))?;
        same("the MTU", &number(config, CONFIG_MTU), &options.mtu)?;
        // A guest keeps the features that it has been offered. So this interface may have more, but
        // not fewer. Those that do not belong to the interface are checked with the registers.
        let saved = registers.offered_features & !COMMON_FEATURES;
        if saved & !feature::ALL != 0 {
            let features = |features| format!("{features:#x}");
            same(
                "the set of features",
                &features(saved),
                &features(feature::ALL),
            )?;
        }

        let offloads = state.offloads();
        let possible = guest_offloads(registers.driver_features);
        InvalidState::check(
            DEVICE,
            &[
                (
                    number(config, CONFIG_STATUS) & !LINK_IS_UP == 0,
                    "the status of the link",
                ),
                (
                    // Without the feature for several pairs, the guest does not look at the first.
                    number(config, CONFIG_PAIRS) == 1 && queue_pairs == 1,
                    "the number of pairs of queues",
                ),
                (
                    offloads.is_possible() && offloads.common(possible) == offloads,
                    "the offloads",
                ),
            ],
        )?;
        let tap = self.0.tap.check();
        tap.map_err(|e| DeviceNotRestored::Host(format!("cannot use the network interface: {e}")))
    }

    /// The link in the registers, which were checked. The device is locked.
    pub(in crate::virtio) fn restored_link(&self, registers: &RegistersState) -> RestoredLink {
        RestoredLink {
            is_up: number(&registers.config, CONFIG_STATUS) & LINK_IS_UP != 0,
            changes: self.0.link_changes.load(Ordering::SeqCst),
        }
    }

    /// Continues with the link of the saved VM. If the operator has changed the link since
    /// [`Self::restored_link`], that is newer, and the device has it already.
    ///
    /// The device is still locked or locked again, as in [`Nic::set_link`]. So nobody changes the
    /// link between the comparison and the change.
    pub(in crate::virtio) fn restore_link(&self, link: RestoredLink) {
        let changes = &self.0.link_changes;
        if changes.load(Ordering::SeqCst) == link.changes && is_up(link.changes) != link.is_up {
            changes.fetch_add(1, Ordering::SeqCst);
        }
    }
}
