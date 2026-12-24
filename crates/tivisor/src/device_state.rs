//! What the states of the fixed devices have in common (S-L1, S-L2).
//!
//! A state is taken while all vCPUs are stopped, and given to the device of a new VM before
//! any vCPU runs. Each device takes its fields apart by name in both directions, so a field
//! that one of them forgets does not compile.
//!
//! States that come from a file are not trusted. A value that the device can never have is an
//! error, and the device then keeps its old state.
//!
//! Interrupt lines are not part of a state, because they follow from it. Setting the state of
//! a device also sets its line, so the state of the IOAPIC has to be set after all devices.
//! Otherwise, the guest could get an interrupt again that it had already.
//!
//! Without a state are the port 0x64, which only accepts the command for a reset, and the port
//! 0x61, where no device is (S-T6, tested in `tests/clock.rs`).

use std::fmt;

/// The state of a device has a value that the device can never have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidState {
    /// Name of the device.
    pub device: &'static str,
    /// Which part of the state is wrong.
    pub item: &'static str,
}

impl fmt::Display for InvalidState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { device, item } = self;
        write!(
            f,
            "the state of the {device} has an impossible value: {item}"
        )
    }
}

impl std::error::Error for InvalidState {}

impl InvalidState {
    /// Fails with the first item whose value is not valid.
    pub(crate) fn check(
        device: &'static str,
        items: &[(bool, &'static str)],
    ) -> Result<(), InvalidState> {
        match items.iter().find(|(valid, _)| !valid) {
            Some(&(_, item)) => Err(Self { device, item }),
            None => Ok(()),
        }
    }
}

/// The same random numbers in every run, for tests.
#[cfg(test)]
pub(crate) fn random_numbers(seed: u64) -> impl FnMut() -> u64 {
    let mut state = 0x9e37_79b9_7f4a_7c15 ^ seed.wrapping_mul(0xd134_2543_de82_ef95);
    move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_wrong_item_is_named() {
        assert_eq!(InvalidState::check("timer", &[(true, "a")]), Ok(()));
        let items = [(true, "a"), (false, "b"), (false, "c")];
        let error = InvalidState::check("timer", &items).unwrap_err();
        let text = "the state of the timer has an impossible value: b";
        assert_eq!(error.to_string(), text);
    }
}
