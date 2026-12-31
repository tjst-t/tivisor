//! The AML code for root ports for hotplug (2.3 in `07-hotplug.md`). It is only there if the VM has such
//! a port.
//!
//! **The code of a saved VM is in its RAM** (or in the files that its firmware can read again), so it can
//! be older than this. The registers behind it must keep their meaning.

use super::event_method;
use crate::aml::{self, ARG0, ARG1, ARG3, LOCAL0, LOCAL1, Method, path};
use crate::hotplug_registers::{PORT, PORTS_LEN};
use crate::power::GeneralEvent;

/// The notification to look for a device again.
const DEVICE_CHECK: u8 = 1;
/// The notification that a device shall be given back.
const EJECT_REQUEST: u8 = 3;

const REGISTERS: &[u8; 4] = b"HPRG";
const CHECK: &[u8; 4] = b"CHEK";
const EJECT: &[u8; 4] = b"EJCT";
const PRESENT: &[u8; 4] = b"PRES";
const REMOVE: &[u8; 4] = b"RMOV";

const ROOT: &[u8; 4] = b"PCI0";
/// What is behind a port.
const BEHIND: &[u8; 4] = b"DEV0";

/// The name of the port in this slot.
fn port_name(slot: u8) -> [u8; 4] {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let digit = |number: u8| DIGITS[usize::from(number)];
    [b'H', b'P', digit(slot >> 4), digit(slot & 0xf)]
}

fn bit(slot: u8) -> Vec<u8> {
    aml::integer(1 << slot)
}

/// The I/O ports of the registers, for the device with the reserved addresses.
pub(super) fn resources() -> Vec<u8> {
    aml::ports(PORT, PORTS_LEN)
}

/// Gives the registers their names, in `\_SB`.
pub(super) fn registers() -> Vec<u8> {
    let fields = aml::fields_of_32_bits(REGISTERS, &[CHECK, EJECT, PRESENT, REMOVE]);
    [aml::io_region(REGISTERS, PORT, PORTS_LEN), fields].concat()
}

/// What is in the PCI root: the ports in these slots, and `_OSC`.
pub(super) fn in_root(ports: &[u8]) -> Vec<u8> {
    let ports = ports.iter().flat_map(|&slot| port(slot));
    ports.chain(osc()).collect()
}

/// The port, and the place behind it. Both are on buses that the guest can search, so they have no
/// `_HID`.
fn port(slot: u8) -> Vec<u8> {
    const NOTHING: u64 = 0;
    /// The device is there, works, and may be shown.
    const PRESENT_AND_WORKING: u64 = 0xf;

    let there = aml::and(&path(&[PRESENT]), &bit(slot));
    let status = [
        aml::if_(&there, &[aml::return_(&aml::integer(PRESENT_AND_WORKING))]),
        aml::return_(&aml::integer(NOTHING)),
    ];
    // The guest only runs this after it has asked to give the device back. The registers do not depend
    // on that.
    let eject = Method::new(b"_EJ0").args(1);
    let behind = aml::device(
        BEHIND,
        &[
            aml::name(b"_ADR", &aml::integer(0)),
            aml::name(b"_SUN", &aml::integer(slot.into())),
            aml::method(b"_STA", &status),
            eject.with(&[aml::store(&bit(slot), &path(&[REMOVE]))]),
        ],
    );
    let address = aml::integer(u64::from(slot) << 16);
    aml::device(&port_name(slot), &[aml::name(b"_ADR", &address), behind])
}

/// Tells the guest which features of PCI Express it may control itself: none. So it uses the ports with
/// the code here, and not with their own registers for hotplug.
///
/// The values are from the ACPI specification, chapter 6.2.11, and from the PCI Firmware Specification,
/// chapter 4.5.
fn osc() -> Vec<u8> {
    /// 33DB4D5B-1FF7-401C-9657-7441C03DD766 in the byte order of a buffer.
    const HOST_BRIDGE: [u8; 16] = [
        0x5b, 0x4d, 0xdb, 0x33, 0xf7, 0x1f, 0x1c, 0x40, 0x96, 0x57, 0x74, 0x41, 0xc0, 0x3d, 0xd7,
        0x66,
    ];
    const REVISION: u64 = 1;
    /// The status, what the guest supports, and what it wants to control.
    const LEN: u64 = 12;
    const CONTROL_OFFSET: u64 = 8;
    const STATUS: &[u8; 4] = b"CDW1";
    const CONTROL: &[u8; 4] = b"CDW3";
    // Bits of the status.
    const FAILED: u64 = 1 << 1;
    const UNKNOWN_UUID: u64 = 1 << 2;
    const UNKNOWN_REVISION: u64 = 1 << 3;
    const CONTROL_MASKED: u64 = 1 << 4;

    let is_shorter = |len| aml::less(&aml::size_of(ARG3), &aml::integer(len));
    let answer = |bit| aml::or(&path(&[STATUS]), &aml::integer(bit), &path(&[STATUS]));
    let control = path(&[CONTROL]);
    let known = [
        aml::if_(&is_shorter(LEN), &[answer(FAILED), aml::return_(ARG3)]),
        aml::dword_field(ARG3, CONTROL_OFFSET, CONTROL),
        aml::if_(
            &control,
            &[
                aml::store(&aml::integer(0), &control),
                answer(CONTROL_MASKED),
            ],
        ),
    ];
    let of_host_bridge = [
        aml::if_(&aml::equal(ARG1, &aml::integer(REVISION)), &known),
        aml::else_(&[answer(UNKNOWN_REVISION)]),
    ];
    let content = [
        // There is no place for any answer.
        aml::if_(&is_shorter(4), &[aml::return_(ARG3)]),
        aml::dword_field(ARG3, 0, STATUS),
        aml::if_(
            &aml::equal(ARG0, &aml::buffer(&HOST_BRIDGE)),
            &of_host_bridge,
        ),
        aml::else_(&[answer(UNKNOWN_UUID)]),
        aml::return_(ARG3),
    ];
    // Two calls at the same time would create the same names.
    Method::new(b"_OSC").args(4).serialized().with(&content)
}

/// The method for the event, in `\_GPE`. It takes the bits away before it tells the guest about them, so
/// a request that comes meanwhile raises the event again.
pub(super) fn event(ports: &[u8]) -> Vec<u8> {
    let register = |name| path(&[b"_SB_", name]);
    let mut content = Vec::new();
    for (name, bits) in [(CHECK, LOCAL0), (EJECT, LOCAL1)] {
        content.push(aml::store(&register(name), bits));
        content.push(aml::store(bits, &register(name)));
    }
    for &slot in ports {
        let behind = path(&[b"_SB_", ROOT, &port_name(slot), BEHIND]);
        for (bits, value) in [(LOCAL0, DEVICE_CHECK), (LOCAL1, EJECT_REQUEST)] {
            let is_set = aml::and(bits, &bit(slot));
            content.push(aml::if_(&is_set, &[aml::notify(&behind, value)]));
        }
    }
    aml::method(&event_method(GeneralEvent::Hotplug), &content)
}
