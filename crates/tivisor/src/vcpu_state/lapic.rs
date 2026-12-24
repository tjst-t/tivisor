//! The LAPIC of a vCPU, in the format of `KVM_GET_LAPIC` with `KVM_CAP_X2APIC_API`.
//!
//! In xAPIC mode, the ID is in bits 24 to 31 of its register. In x2APIC mode, it uses all
//! 32 bits. The mode is in `apic_base` of the special registers.

use std::fmt;

use kvm_bindings::kvm_lapic_state;

/// Offsets of the registers. Those with 256 bits have 32 bits at every 16 bytes.
const TASK_PRIORITY: usize = 0x80;
const PROCESSOR_PRIORITY: usize = 0xa0;
const IN_SERVICE: usize = 0x100;
const TRIGGER_MODE: usize = 0x180;
const INTERRUPT_REQUEST: usize = 0x200;
const LVT_TIMER: usize = 0x320;
const TIMER_INITIAL: usize = 0x380;
const TIMER_CURRENT: usize = 0x390;

const LVT_MASKED: u32 = 1 << 16;

/// How the timer of a LAPIC works.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerMode {
    /// It counts down once.
    OneShot,
    /// It counts down again and again.
    Periodic,
    /// It waits until the TSC reaches a value.
    TscDeadline,
}

/// The timer of a LAPIC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timer {
    /// How it works. `None` for the reserved value.
    pub mode: Option<TimerMode>,
    /// The vector of its interrupt.
    pub vector: u8,
    /// Whether it sends no interrupts.
    pub masked: bool,
    /// Where it begins to count. Not used in the mode with the TSC.
    pub initial: u32,
    /// What is left until it reaches 0. This goes on while the vCPU is stopped.
    pub remaining: u32,
}

/// The registers of a LAPIC.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct LapicState([u8; 1024]);

impl LapicState {
    pub(crate) fn from_kvm(state: &kvm_lapic_state) -> Self {
        Self(state.regs.map(|byte| byte as u8))
    }

    pub(super) fn to_kvm(self) -> kvm_lapic_state {
        kvm_lapic_state {
            regs: self.0.map(|byte| byte as _),
        }
    }

    /// The registers as KVM has them.
    pub fn from_bytes(bytes: [u8; 1024]) -> Self {
        Self(bytes)
    }

    /// The registers as KVM has them.
    pub fn as_bytes(&self) -> &[u8; 1024] {
        &self.0
    }

    pub(crate) fn register(&self, offset: usize) -> u32 {
        let bytes = self.0[offset..offset + 4].try_into();
        u32::from_le_bytes(bytes.expect("the length is 4"))
    }

    fn set_register(&mut self, offset: usize, value: u32) {
        self.0[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn bit(&self, first: usize, vector: u8) -> bool {
        let (offset, bit) = place(first, vector);
        self.register(offset) >> bit & 1 == 1
    }

    /// Whether the interrupt waits for its delivery (IRR).
    pub fn is_requested(&self, vector: u8) -> bool {
        self.bit(INTERRUPT_REQUEST, vector)
    }

    /// Whether the guest handles the interrupt and has not sent the EOI (ISR).
    pub fn is_in_service(&self, vector: u8) -> bool {
        self.bit(IN_SERVICE, vector)
    }

    /// Whether the last interrupt with this vector was level-triggered (TMR).
    pub fn is_level_triggered(&self, vector: u8) -> bool {
        self.bit(TRIGGER_MODE, vector)
    }

    /// The task priority. CR8 has its bits 4 to 7.
    pub fn task_priority(&self) -> u8 {
        self.register(TASK_PRIORITY) as u8
    }

    /// The timer.
    pub fn timer(&self) -> Timer {
        let entry = self.register(LVT_TIMER);
        Timer {
            mode: match entry >> 17 & 0b11 {
                0b00 => Some(TimerMode::OneShot),
                0b01 => Some(TimerMode::Periodic),
                0b10 => Some(TimerMode::TscDeadline),
                _ => None,
            },
            vector: entry as u8,
            masked: entry & LVT_MASKED != 0,
            initial: self.register(TIMER_INITIAL),
            remaining: self.register(TIMER_CURRENT),
        }
    }

    /// Changes what is left of the timer, for a clock that moves (S-T3).
    pub fn set_timer_remaining(&mut self, remaining: u32) {
        self.set_register(TIMER_CURRENT, remaining);
    }

    pub(super) fn uses_tsc_deadline(&self) -> bool {
        self.timer().mode == Some(TimerMode::TscDeadline)
    }

    /// Whether these registers, which KVM has now, are those that it was given. What the
    /// time can change, and what KVM calculates, does not matter.
    pub(super) fn has_kept(mut self, given: &Self) -> bool {
        let mut given = *given;
        let timer = given.timer();
        for state in [&mut self, &mut given] {
            state.set_register(TIMER_CURRENT, 0);
            state.set_register(PROCESSOR_PRIORITY, 0);
        }
        // The timer can end at any moment, and request its interrupt. With a deadline, it
        // does not run yet.
        if !timer.masked && !given.uses_tsc_deadline() && !given.is_requested(timer.vector) {
            let (offset, bit) = place(INTERRUPT_REQUEST, timer.vector);
            self.set_register(offset, self.register(offset) & !(1 << bit));
        }
        self == given
    }
}

/// The offset of the register with the bit for `vector`, and the bit.
fn place(first: usize, vector: u8) -> (usize, u8) {
    (first + usize::from(vector / 32) * 16, vector % 32)
}

impl fmt::Debug for LapicState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let registers = (0..self.0.len()).step_by(16);
        let used = registers.map(|r| (r, self.register(r)));
        f.debug_map()
            .entries(used.filter(|(_, v)| *v != 0))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_vector_has_its_own_bit() {
        type Read = fn(&LapicState, u8) -> bool;
        let sets: [(usize, Read); 3] = [
            (0x100, LapicState::is_in_service),
            (0x180, LapicState::is_level_triggered),
            (0x200, LapicState::is_requested),
        ];
        for vector in 0..=255u8 {
            for (first, _) in sets {
                let mut bytes = [0; 1024];
                let n = usize::from(vector);
                bytes[first + n / 32 * 16 + n % 32 / 8] = 1 << (n % 8);
                let state = LapicState::from_bytes(bytes);
                for (other, read) in sets {
                    for v in 0..=255 {
                        assert_eq!(read(&state, v), (other, v) == (first, vector));
                    }
                }
            }
        }
    }

    #[test]
    fn the_timer_is_decoded() {
        let mut state = LapicState::from_bytes([0; 1024]);
        state.set_register(0x320, 0x2_00ec);
        state.set_register(0x380, 1000);
        state.set_timer_remaining(700);
        let timer = Timer {
            mode: Some(TimerMode::Periodic),
            vector: 0xec,
            masked: false,
            initial: 1000,
            remaining: 700,
        };
        assert_eq!(state.timer(), timer);
        state.set_register(0x320, 0x5_00ec);
        let timer = state.timer();
        assert_eq!(
            (timer.mode, timer.masked),
            (Some(TimerMode::TscDeadline), true)
        );
        state.set_register(0x320, 0x6_00ec);
        assert_eq!(state.timer().mode, None);
        state.set_register(0x320, 0xec);
        assert_eq!(state.timer().mode, Some(TimerMode::OneShot));
    }

    #[test]
    fn only_what_time_changes_is_ignored() {
        const TIMER: u32 = 0x30;
        const REQUEST: (usize, u32) = (0x210, 1 << 16);
        let state = |timer, changes: &[(usize, u32)]| {
            let mut state = LapicState::from_bytes([0; 1024]);
            state.set_register(0x320, timer);
            for (register, value) in changes {
                state.set_register(*register, *value);
            }
            state
        };
        let given = state(TIMER, &[]);
        for change in [(0x390, 5), (0xa0, 5), REQUEST] {
            assert!(state(TIMER, &[change]).has_kept(&given), "{change:x?}");
        }
        for change in [(0x210, 1 << 17), (0x380, 1), (0x80, 1), (0x110, 1 << 16)] {
            assert!(!state(TIMER, &[change]).has_kept(&given), "{change:x?}");
        }
        // A request must not get lost, and a timer that does not run cannot add one.
        assert!(!given.has_kept(&state(TIMER, &[REQUEST])));
        assert!(state(TIMER, &[REQUEST]).has_kept(&state(TIMER, &[REQUEST])));
        for timer in [TIMER | LVT_MASKED, TIMER | 0b10 << 17] {
            assert!(!state(timer, &[REQUEST]).has_kept(&state(timer, &[])));
        }
    }
}
