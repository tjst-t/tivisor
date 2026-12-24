//! The clocks of a guest on the real KVM (S-T1 to S-T6).

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/remote.rs"]
mod remote;
use remote::Remote;

/// There is no PIT and no device at this port. Linux measures the TSC with channel 2 of the
/// PIT, and waits until the port says that the delay is over. It would wait forever if the
/// bit stayed 0 (S-T6).
#[test]
fn port_0x61_says_that_the_delay_of_the_pit_is_over() {
    const PORT: u16 = 0x61;
    const OUTPUT_OF_CHANNEL_2: u8 = 1 << 5;
    const GATE: u8 = 1 << 0;
    const SPEAKER: u8 = 1 << 1;
    let mut guest = Remote::new(1);
    assert_ne!(guest.in8(PORT) & OUTPUT_OF_CHANNEL_2, 0);
    // As Linux does it: the gate is open, the speaker is off, and channel 2 counts once.
    let value = guest.in8(PORT) & !SPEAKER | GATE;
    guest.out8(PORT, value);
    for (port, value) in [(0x43, 0xb0), (0x42, 0xff), (0x42, 0xff)] {
        guest.out8(port, value);
    }
    assert_ne!(guest.in8(PORT) & OUTPUT_OF_CHANNEL_2, 0);
    // With the gate closed, too.
    guest.out8(PORT, 0);
    assert_ne!(guest.in8(PORT) & OUTPUT_OF_CHANNEL_2, 0);
}
