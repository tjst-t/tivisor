//! The LAPIC of a vCPU, in the format of `KVM_GET_LAPIC` with `KVM_CAP_X2APIC_API`.
//!
//! In xAPIC mode, the ID is in bits 24 to 31 of its register. In x2APIC mode, it uses all
//! 32 bits. The mode is in `apic_base` of the special registers.

use std::fmt;
use std::time::Duration;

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
const TIMER_DIVIDE: usize = 0x3e0;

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

    /// How many nanoseconds the timer needs for one step. The clock of its bus has 1 GHz in
    /// KVM.
    fn timer_step(&self) -> u32 {
        let register = self.register(TIMER_DIVIDE);
        // Bits 0, 1 and 3 are a number. 0 stands for 2, 1 for 4, and so on, but 7 for 1.
        let number = register & 0b11 | register >> 1 & 0b100;
        1 << ((number + 1) % 8)
    }

    /// Makes what is left of the timer as it was this much earlier (S-L1). The time is known
    /// only as the least and the most that it can be.
    ///
    /// The result can be too long, but never too short.
    pub(super) fn turn_back_timer(&mut self, [least, most]: [Duration; 2]) {
        let timer = self.timer();
        let counts = matches!(timer.mode, Some(TimerMode::OneShot | TimerMode::Periodic));
        // At 0, the interrupt has not reached the LAPIC yet. It comes after the restore.
        if !counts || timer.remaining == 0 || timer.initial == 0 {
            return;
        }
        let step = self.timer_step().into();
        let left = u128::from(timer.remaining);
        let least = left + least.as_nanos() / step;
        // One more, because a part of a step was cut off.
        let most = left + most.as_nanos().div_ceil(step) + 1;
        let initial = u128::from(timer.initial);
        // How many periods have ended in between. At the start of a period, all of it is left.
        let ended = |left: u128| (left - 1) / initial;
        let seen = timer.mode == Some(TimerMode::OneShot) || self.is_requested(timer.vector);
        let remaining = if most <= initial {
            most
        } else if seen || ended(least) != ended(most) {
            // A one-shot timer cannot have started later. If an interrupt waits, the guest gets
            // it at once, and the next one after a whole period. If it is not certain in which
            // period the moment was, it was close to the start of one. What is left would seem
            // to be almost nothing, and the interrupt would come a whole period too early.
            initial
        } else {
            // At least one period has ended, and its interrupt will never be seen. It has to
            // come again.
            most - ended(most) * initial
        };
        self.set_timer_remaining(remaining as u32);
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

    #[test]
    fn each_divider_of_the_timer_is_a_time() {
        let mut state = LapicState::from_bytes([0; 1024]);
        let steps = [
            0b0000, 0b0001, 0b0010, 0b0011, 0b1000, 0b1001, 0b1010, 0b1011,
        ];
        for (divider, step) in steps.into_iter().zip([2, 4, 8, 16, 32, 64, 128, 1]) {
            state.set_register(TIMER_DIVIDE, divider);
            assert_eq!(state.timer_step(), step);
        }
    }

    #[test]
    fn a_timer_that_was_never_set_stays_as_it_is() {
        let mut state = LapicState::from_bytes([0; 1024]);
        // Only in a state that nobody has checked.
        state.set_timer_remaining(5);
        let before = state;
        state.turn_back_timer([Duration::from_secs(1); 2]);
        assert_eq!(state, before);
    }

    #[test]
    fn a_timer_can_be_turned_back() {
        const ONE_SHOT: u32 = 0;
        const PERIODIC: u32 = 1 << 17;
        const DEADLINE: u32 = 2 << 17;
        const VECTOR: u8 = 0x45;
        // Mode, whether its interrupt waits, what is left, the least and the most time in
        // steps, the result. One step more is always added.
        let cases = [
            (ONE_SHOT, false, 300, [0, 0], 301),
            (ONE_SHOT, false, 300, [90, 100], 401),
            (ONE_SHOT, false, 300, [699, 699], 1000),
            (ONE_SHOT, false, 300, [700, 700], 1000),
            (ONE_SHOT, false, 300, [1 << 40, 1 << 40], 1000),
            (ONE_SHOT, false, 0, [100, 100], 0),
            (PERIODIC, false, 300, [90, 100], 401),
            (PERIODIC, false, 300, [699, 699], 1000),
            // The timer had just started, or was about to end.
            (PERIODIC, false, 300, [700, 700], 1000),
            (PERIODIC, false, 990, [5, 30], 1000),
            (PERIODIC, false, 300, [1690, 1710], 1000),
            // The time was not measured well enough for this period.
            (PERIODIC, false, 300, [100, 5000], 1000),
            // The end of a period was not seen, so it comes again.
            (PERIODIC, false, 300, [701, 701], 2),
            (PERIODIC, false, 300, [1699, 1699], 1000),
            (PERIODIC, false, 300, [2790, 2800], 101),
            // It waits in the LAPIC, so the next one comes after a whole period.
            (PERIODIC, true, 300, [750, 750], 1000),
            (PERIODIC, true, 300, [100, 100], 401),
            (PERIODIC, false, 0, [100, 100], 0),
            (DEADLINE, false, 300, [100, 100], 300),
        ];
        for (mode, waits, remaining, [least, most], result) in cases {
            let mut state = LapicState::from_bytes([0; 1024]);
            state.set_register(TIMER_DIVIDE, 0b0011);
            state.set_register(0x320, mode | u32::from(VECTOR));
            state.set_register(0x380, 1000);
            state.set_timer_remaining(remaining);
            let (offset, bit) = place(INTERRUPT_REQUEST, VECTOR);
            state.set_register(offset, u32::from(waits) << bit);
            let before = state;
            // 16 ns for each step. A part of a step counts for the most, but not for the least.
            for (more, less) in [(0, 0), (15, 15)] {
                state = before;
                let least = Duration::from_nanos(least * 16 + more);
                let most = Duration::from_nanos(u64::saturating_sub(most * 16, less));
                state.turn_back_timer([least, most]);
                let left = state.register(TIMER_CURRENT);
                assert_eq!(
                    left, result,
                    "{mode:#x} {waits} {remaining} {least:?} {most:?}"
                );
            }
            // Nothing else changes.
            state.set_timer_remaining(remaining);
            assert_eq!(state, before);
        }
    }
}
