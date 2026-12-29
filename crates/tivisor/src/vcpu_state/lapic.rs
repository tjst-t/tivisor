//! The LAPIC of a vCPU, in the format of `KVM_GET_LAPIC` with `KVM_CAP_X2APIC_API`.
//!
//! In xAPIC mode, the ID is in bits 24 to 31 of its register. In x2APIC mode, it uses all
//! 32 bits. The mode is in `apic_base` of the special registers.

use std::fmt;
use std::time::Duration;

use kvm_bindings::kvm_lapic_state;

use crate::clock::VcpuClock;
use crate::saved::ItemError;
use crate::saved::format::{Item, Layout, Reader};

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

impl Item<ItemError> for LapicState {
    const MIN_LEN: usize = 1024;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), ItemError> {
        // Fails to compile if there is more than the registers.
        let Self(registers) = self;
        registers.write(out)
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, ItemError> {
        Item::read(input).map(Self)
    }

    fn layout(layout: &mut Layout) -> String {
        <[u8; 1024] as Item<ItemError>>::layout(layout)
    }
}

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

    /// Removes what is left above the initial count. KVM makes very short periods longer, and
    /// then more can be left than the guest has set.
    pub(super) fn limit_timer(&mut self) {
        let timer = self.timer();
        self.set_timer_remaining(timer.remaining.min(timer.initial));
    }

    /// How many nanoseconds the timer needs for one step. The clock of its bus has 1 GHz in
    /// KVM.
    fn timer_step(&self) -> u32 {
        let register = self.register(TIMER_DIVIDE);
        // Bits 0, 1 and 3 are a number. 0 stands for 2, 1 for 4, and so on, but 7 for 1.
        let number = register & 0b11 | register >> 1 & 0b100;
        1 << ((number + 1) % 8)
    }

    /// What the guest has set. Only the guest or an INIT changes it.
    fn timer_settings(&self) -> [u32; 3] {
        [LVT_TIMER, TIMER_INITIAL, TIMER_DIVIDE].map(|offset| self.register(offset))
    }

    /// Whether the timer counts now, in a mode without the TSC.
    fn counts(&self) -> bool {
        self.has_count() && self.timer().remaining != 0
    }

    /// Whether the guest has started the timer in a mode that counts. It can also have ended.
    fn has_count(&self) -> bool {
        let timer = self.timer();
        let has_count = matches!(timer.mode, Some(TimerMode::OneShot | TimerMode::Periodic));
        has_count && timer.initial != 0
    }

    /// Makes the timer, and the TSC deadline of the vCPU, what they were at the moment of the
    /// clocks (S-L1). `known` was read at most `since` ago, and at least `until_clocks` before
    /// that moment. The vCPU did not run in between. `is_enabled` is as for [`Self::count`].
    ///
    /// If the guest's settings of the timer have changed since then, an INIT has reset the
    /// LAPIC. A device can send one while it is being stopped. The old timer does not exist any
    /// more, so everything stays as it was read.
    pub(super) fn move_timer_to_clocks(
        &mut self,
        tsc_deadline: &mut u64,
        known: &VcpuClock,
        since: Duration,
        until_clocks: Duration,
        is_enabled: bool,
    ) {
        if self.timer_settings() != known.lapic.timer_settings() {
            return;
        }
        self.take_back_timer(&known.lapic, since);
        self.count(until_clocks, is_enabled);
        if known.tsc_deadline != 0 && *tsc_deadline == 0 {
            // It has passed since then. The restored vCPU gets the interrupt from the deadline.
            self.take_back_request(&known.lapic);
            *tsc_deadline = known.tsc_deadline;
        }
    }

    /// Lets the timer count for this time. If it ends, its interrupt is still to come: a
    /// periodic timer requests it here and begins the next period, and a timer for one shot
    /// is about to end.
    ///
    /// At 0, nothing changes. The timer has ended before, and the restore handles that (S-T3).
    ///
    /// The guest can turn the whole LAPIC off, which these registers do not show. The timer then
    /// counts, but nothing can request an interrupt.
    pub(super) fn count(&mut self, time: Duration, is_enabled: bool) {
        if !self.counts() {
            return;
        }
        let timer = self.timer();
        let steps = time.as_nanos() / u128::from(self.timer_step());
        let left = u128::from(timer.remaining);
        let remaining = if steps < left {
            left - steps
        } else if timer.mode == Some(TimerMode::OneShot) {
            1
        } else {
            if is_enabled && !timer.masked && !self.is_requested(timer.vector) {
                // As the CPU does when it accepts an edge-triggered interrupt. The bit can be
                // left from a level-triggered one.
                self.set_bit(TRIGGER_MODE, timer.vector, false);
                self.set_requested(timer.vector, true);
            }
            let initial = u128::from(timer.initial);
            initial - (steps - left) % initial
        };
        self.set_timer_remaining(remaining as u32);
    }

    /// The TSC deadline that belongs to these registers. It was read before them and again after
    /// them, while the vCPU was stopped, and becomes 0 when KVM requests the interrupt.
    ///
    /// KVM 7.0 did that only when the vCPU ran again. If another version does it at once, the
    /// state must have the deadline or the request. With both, the guest would get two
    /// interrupts, and with neither, the timer would never work again.
    pub(super) fn open_deadline(&self, before: u64, after: u64) -> u64 {
        if after == 0 && self.is_requested(self.timer().vector) {
            return 0;
        }
        before
    }

    /// Takes back what the timer has done since `earlier`, at most this long ago. The vCPU did
    /// not run in between.
    ///
    /// If the timer has ended, KVM can have requested its interrupt already. The request goes
    /// away, because the timer will end again. A device that uses the same vector does not lose
    /// its interrupt: the guest gets one at the end of the timer, and could not distinguish two.
    fn take_back_timer(&mut self, earlier: &Self, time: Duration) {
        if !earlier.counts() {
            return;
        }
        let timer = earlier.timer();
        let most = time.as_nanos().div_ceil(self.timer_step().into());
        if most >= timer.remaining.into() {
            self.take_back_request(earlier);
        }
        self.set_timer_remaining(timer.remaining);
    }

    /// Takes back the request of the timer, if it is new since `earlier`.
    fn take_back_request(&mut self, earlier: &Self) {
        let timer = earlier.timer();
        if !timer.masked && !earlier.is_requested(timer.vector) {
            self.set_requested(timer.vector, false);
        }
    }

    fn set_requested(&mut self, vector: u8, requested: bool) {
        self.set_bit(INTERRUPT_REQUEST, vector, requested);
    }

    fn set_bit(&mut self, first: usize, vector: u8, value: bool) {
        let (offset, bit) = place(first, vector);
        let others = self.register(offset) & !(1 << bit);
        self.set_register(offset, others | u32::from(value) << bit);
    }

    pub(super) fn uses_tsc_deadline(&self) -> bool {
        self.timer().mode == Some(TimerMode::TscDeadline)
    }

    /// Whether these registers, which KVM has now, are those that it was given. What the
    /// time can change, and what KVM calculates, does not matter. `is_enabled` is as for
    /// [`Self::count`].
    pub(super) fn has_kept(mut self, given: &Self, is_enabled: bool) -> bool {
        let mut given = *given;
        let timer = given.timer();
        for state in [&mut self, &mut given] {
            state.set_register(TIMER_CURRENT, 0);
            state.set_register(PROCESSOR_PRIORITY, 0);
        }
        // The timer can end at any moment, and request its interrupt. This is also so if nothing
        // is left: KVM starts it again when it gets the registers, and it ends at once (S-T3).
        // Without an initial count, it never ends. With a deadline, it does not run yet.
        let can_end = is_enabled && !timer.masked && given.has_count();
        if can_end && self.is_requested(timer.vector) {
            self.set_requested(timer.vector, given.is_requested(timer.vector));
            // The new request is edge-triggered, which clears the bit of an older one. That one
            // can also still wait: a level-triggered input can have the same vector, and the two
            // become one. A CPU may do this, but no test has seen KVM do it before the vCPU runs
            // (Intel, Linux 6.12 and 7.0). AMD was not tested.
            if !self.is_level_triggered(timer.vector) {
                let was_level = given.is_level_triggered(timer.vector);
                self.set_bit(TRIGGER_MODE, timer.vector, was_level);
            }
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
    use std::time::Instant;

    use super::*;
    use crate::ioapic::{IoapicState, Msi, PinState};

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
            state.set_register(0x380, 9);
            for (register, value) in changes {
                state.set_register(*register, *value);
            }
            state
        };
        let given = state(TIMER, &[]);
        for change in [(0x390, 5), (0xa0, 5), REQUEST] {
            assert!(
                state(TIMER, &[change]).has_kept(&given, true),
                "{change:x?}"
            );
        }
        for change in [(0x210, 1 << 17), (0x380, 1), (0x80, 1), (0x110, 1 << 16)] {
            assert!(
                !state(TIMER, &[change]).has_kept(&given, true),
                "{change:x?}"
            );
        }
        // The request clears the trigger mode that an older interrupt has left, but nothing else
        // changes it.
        const LEVEL: (usize, u32) = (0x190, 1 << 16);
        let level = state(TIMER, &[LEVEL]);
        assert!(state(TIMER, &[REQUEST]).has_kept(&level, true));
        assert!(!state(TIMER, &[]).has_kept(&level, true));
        assert!(!state(TIMER, &[REQUEST, LEVEL]).has_kept(&given, true));
        // The older one can still wait.
        let waits = [REQUEST, LEVEL];
        for timer in [TIMER, TIMER | 0b01 << 17] {
            assert!(state(timer, &[REQUEST]).has_kept(&state(timer, &waits), true));
        }
        assert!(state(TIMER, &waits).has_kept(&state(TIMER, &waits), true));
        assert!(!state(TIMER, &[LEVEL]).has_kept(&state(TIMER, &waits), true));
        assert!(!state(TIMER, &[]).has_kept(&state(TIMER, &waits), true));
        assert!(!state(TIMER, &waits).has_kept(&state(TIMER, &[REQUEST]), true));
        // It does not matter how much is left.
        for left in [0, 5] {
            let left = (0x390, left);
            assert!(state(TIMER, &[REQUEST]).has_kept(&state(TIMER, &[left]), true));
            assert!(
                state(TIMER, &[REQUEST]).has_kept(&state(TIMER, &[REQUEST, LEVEL, left]), true)
            );
        }
        // While the whole LAPIC is off, nothing can request an interrupt.
        for timer in [TIMER, TIMER | 0b01 << 17] {
            let given = state(timer, &[]);
            assert!(!state(timer, &[REQUEST]).has_kept(&given, false));
            assert!(!state(timer, &[REQUEST]).has_kept(&state(timer, &waits), false));
            assert!(state(timer, &[(0x390, 5)]).has_kept(&given, false));
        }
        // This is only so for the vector of the timer, and only if it runs.
        const RESERVED: u32 = 0b11 << 17;
        let others = [TIMER | LVT_MASKED, TIMER | 0b10 << 17, TIMER | RESERVED];
        for timer in others.into_iter().chain([TIMER + 1]) {
            assert!(!state(timer, &[REQUEST]).has_kept(&state(timer, &waits), true));
            assert!(state(timer, &waits).has_kept(&state(timer, &waits), true));
        }
        // A request must not get lost, and a timer that does not run cannot add one.
        assert!(!given.has_kept(&state(TIMER, &[REQUEST]), true));
        assert!(state(TIMER, &[REQUEST]).has_kept(&state(TIMER, &[REQUEST]), true));
        for timer in others {
            assert!(!state(timer, &[REQUEST]).has_kept(&state(timer, &[]), true));
        }
        // Without an initial count, it does not run either.
        const STOPPED: (usize, u32) = (0x380, 0);
        for timer in [TIMER, TIMER | 0b01 << 17] {
            let now = state(timer, &[STOPPED, REQUEST]);
            assert!(!now.has_kept(&state(timer, &[STOPPED]), true));
            assert!(!now.has_kept(&state(timer, &[STOPPED, REQUEST, LEVEL]), true));
            assert!(now.has_kept(&now, true));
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

    const ONE_SHOT: u32 = 0;
    const PERIODIC: u32 = 1 << 17;
    const DEADLINE: u32 = 2 << 17;
    const VECTOR: u8 = 0x45;

    /// A timer with 1000 steps of 16 ns.
    fn counting(mode: u32, requested: bool, remaining: u32) -> LapicState {
        let mut state = LapicState::from_bytes([0; 1024]);
        state.set_register(TIMER_DIVIDE, 0b0011);
        state.set_register(LVT_TIMER, mode | u32::from(VECTOR));
        state.set_register(TIMER_INITIAL, 1000);
        state.set_timer_remaining(remaining);
        // Another request always stays.
        state.set_requested(VECTOR + 1, true);
        state.set_requested(VECTOR, requested);
        state
    }

    #[test]
    fn a_timer_has_at_most_its_initial_count_left() {
        for (remaining, expected) in [(0, 0), (999, 999), (1000, 1000), (1001, 1000)] {
            let mut state = counting(PERIODIC, false, remaining);
            state.limit_timer();
            assert_eq!(state, counting(PERIODIC, false, expected));
        }
    }

    #[test]
    fn a_timer_can_count() {
        // Mode, whether its interrupt is requested, what is left, the time in steps, and both
        // afterwards.
        let cases = [
            (ONE_SHOT, false, 300, 0, (false, 300)),
            (ONE_SHOT, false, 300, 299, (false, 1)),
            (ONE_SHOT, false, 300, 300, (false, 1)),
            (ONE_SHOT, false, 300, 1 << 40, (false, 1)),
            (ONE_SHOT, true, 300, 100, (true, 200)),
            (ONE_SHOT, false, 0, 100, (false, 0)),
            (PERIODIC, false, 300, 100, (false, 200)),
            (PERIODIC, false, 300, 299, (false, 1)),
            // A whole period begins.
            (PERIODIC, false, 300, 300, (true, 1000)),
            (PERIODIC, false, 300, 301, (true, 999)),
            (PERIODIC, false, 300, 1299, (true, 1)),
            (PERIODIC, false, 300, 1300, (true, 1000)),
            (PERIODIC, false, 300, 5301, (true, 999)),
            (PERIODIC, true, 300, 100, (true, 200)),
            (PERIODIC, false, 0, 100, (false, 0)),
            (PERIODIC | LVT_MASKED, false, 300, 301, (false, 999)),
            (DEADLINE, false, 300, 100, (false, 300)),
        ];
        for (mode, requested, remaining, time, (requests, left)) in cases {
            // A part of a step does not count, so the timer is never early.
            for more in [0, 15] {
                let mut state = counting(mode, requested, remaining);
                state.count(Duration::from_nanos(time * 16 + more), true);
                let expected = counting(mode, requests, left);
                assert_eq!(state, expected, "{mode:#x} {requested} {remaining} {time}");
            }
        }
        let mut state = counting(PERIODIC, false, 5);
        state.set_register(TIMER_INITIAL, 0);
        let before = state;
        state.count(Duration::from_secs(1), true);
        assert_eq!(state, before);
    }

    /// Whether the IOAPIC has an input that waits for the EOI of a level-triggered interrupt
    /// with the vector of the timer, which has already come, depends on this.
    #[test]
    fn a_request_of_the_timer_is_edge_triggered() {
        let level = |requested, remaining| {
            let mut state = counting(PERIODIC, requested, remaining);
            state.set_bit(TRIGGER_MODE, VECTOR, true);
            state.set_bit(TRIGGER_MODE, VECTOR + 1, true);
            state
        };
        let count = |mut state: LapicState, steps: u64| {
            state.count(Duration::from_nanos(steps * 16), true);
            state
        };
        // The bit is left from an interrupt that has ended.
        let mut expected = counting(PERIODIC, true, 999);
        expected.set_bit(TRIGGER_MODE, VECTOR + 1, true);
        let ended = count(level(false, 300), 301);
        assert_eq!(ended, expected);
        let mut ioapic = waiting_ioapic();
        assert_eq!(ioapic.accept_unreported_eois([&ended]), 24);
        // The new request joins the one that is there, or there is none.
        assert_eq!(count(level(true, 300), 301), level(true, 999));
        assert_eq!(count(level(false, 300), 100), level(false, 200));
    }

    /// The guest has turned the LAPIC off.
    #[test]
    fn a_disabled_lapic_requests_no_interrupt() {
        let mut state = counting(PERIODIC, false, 300);
        state.count(Duration::from_nanos(301 * 16), false);
        assert_eq!(state, counting(PERIODIC, false, 999));
        // One that has been requested before stays.
        let mut state = counting(PERIODIC, true, 300);
        state.count(Duration::from_nanos(301 * 16), false);
        assert_eq!(state, counting(PERIODIC, true, 999));
    }

    /// The clocks and the state are read one after the other. Each time, the deadline is read,
    /// then the LAPIC, then the deadline again. KVM can handle the end of the timer at any
    /// moment in between.
    #[test]
    fn a_deadline_is_saved_with_the_time_or_with_the_request() {
        const TIME: u64 = 7;
        /// Later than the last reading.
        const NEVER: usize = 6;
        for end in 0..=NEVER {
            for older in [false, true] {
                let deadline = |moment| if moment < end { TIME } else { 0 };
                let lapic = |moment| counting(DEADLINE, older || moment >= end, 0);
                let read = |first| {
                    let lapic = lapic(first + 1);
                    let deadline = lapic.open_deadline(deadline(first), deadline(first + 2));
                    (lapic, deadline)
                };
                let (lapic, tsc_deadline) = read(0);
                // Also without the clocks.
                if older {
                    assert!(lapic.is_requested(VECTOR));
                } else {
                    assert_ne!(lapic.is_requested(VECTOR), tsc_deadline == TIME, "{end}");
                }
                let known = VcpuClock {
                    vm: 0,
                    vcpu: 0,
                    runs: 0,
                    tsc_offset: 0,
                    lapic,
                    tsc_deadline,
                    read: [Instant::now(); 2],
                };
                let (mut state, mut left) = read(3);
                let (since, until) = (Duration::from_nanos(900), Duration::from_nanos(100));
                state.move_timer_to_clocks(&mut left, &known, since, until, true);
                let requested = state.is_requested(VECTOR);
                if older {
                    // The guest cannot distinguish two requests, so the timer may add one.
                    assert!(requested, "{end}");
                } else {
                    assert_ne!(requested, left == TIME, "{end}: {requested} {left}");
                }
                assert!(left == 0 || left == TIME);
            }
        }
    }

    #[test]
    fn a_timer_is_moved_to_the_clocks() {
        // Mode; whether the interrupt is requested, what is left and the deadline, each time:
        // when the timer was read, now, and in the result. The clocks came 100 steps after the
        // first reading, and the second one 900 steps after it.
        let cases = [
            (PERIODIC, (false, 300, 0), (true, 400, 0), (false, 200, 0)),
            (PERIODIC, (false, 50, 0), (true, 150, 0), (true, 950, 0)),
            (ONE_SHOT, (false, 300, 0), (true, 0, 0), (false, 200, 0)),
            // The deadline has not passed, or KVM keeps it.
            (DEADLINE, (false, 0, 7), (false, 0, 7), (false, 0, 7)),
            // KVM has requested the interrupt instead.
            (DEADLINE, (false, 0, 7), (true, 0, 0), (false, 0, 7)),
            // An older request belongs to the guest.
            (DEADLINE, (true, 0, 7), (true, 0, 0), (true, 0, 7)),
            // There was no deadline, so a device has sent this.
            (DEADLINE, (false, 0, 0), (true, 0, 0), (true, 0, 0)),
        ];
        for (mode, earlier, now, result) in cases {
            let read = |(requested, left, deadline)| (counting(mode, requested, left), deadline);
            let (lapic, tsc_deadline) = read(earlier);
            let known = VcpuClock {
                vm: 0,
                vcpu: 0,
                runs: 0,
                tsc_offset: 0,
                lapic,
                tsc_deadline,
                read: [Instant::now(); 2],
            };
            let (mut state, mut deadline) = read(now);
            let [until_clocks, since] = [100, 900].map(|steps| Duration::from_nanos(steps * 16));
            state.move_timer_to_clocks(&mut deadline, &known, since, until_clocks, true);
            assert_eq!(
                (state, deadline),
                read(result),
                "{mode:#x} {earlier:?} {now:?}"
            );
        }
    }

    /// Each register of the timer can be the only one that an INIT changes.
    #[test]
    fn a_timer_that_was_reset_does_not_come_back() {
        let changes = [
            (LVT_TIMER, LVT_MASKED),
            (TIMER_INITIAL, 0),
            (TIMER_DIVIDE, 0),
        ];
        for mode in [ONE_SHOT, PERIODIC, DEADLINE] {
            for (register, value) in changes {
                let known = VcpuClock {
                    vm: 0,
                    vcpu: 0,
                    runs: 0,
                    tsc_offset: 0,
                    lapic: counting(mode, false, 300),
                    tsc_deadline: if mode == DEADLINE { 7 } else { 0 },
                    read: [Instant::now(); 2],
                };
                let mut state = counting(mode, false, 0);
                state.set_register(register, value);
                let (expected, mut deadline) = (state, 0);
                let [until_clocks, since] =
                    [100, 900].map(|steps| Duration::from_nanos(steps * 16));
                state.move_timer_to_clocks(&mut deadline, &known, since, until_clocks, true);
                assert_eq!((state, deadline), (expected, 0), "{mode:#x} {register:#x}");
            }
        }
    }

    /// Each input waits for the EOI of a level-triggered interrupt with `VECTOR`.
    fn waiting_ioapic() -> IoapicState {
        let pin = PinState {
            entry: 1 << 15 | u64::from(VECTOR),
            remote_irr: true,
            route: Some(Msi {
                address: 0xfee0_0000,
                data: 1 << 15 | u32::from(VECTOR),
            }),
        };
        IoapicState {
            selected: 0,
            id: 0,
            pins: [pin; 24],
        }
    }

    /// A device can use the vector of the timer. Its request then goes away too, so the IOAPIC
    /// must send it again after the restore.
    #[test]
    fn a_level_interrupt_that_goes_away_is_not_unfinished() {
        let requested = |remaining| {
            let mut state = counting(PERIODIC, true, remaining);
            state.set_bit(TRIGGER_MODE, VECTOR, true);
            state
        };
        let mut ioapic = waiting_ioapic();
        let mut lapic = requested(0);
        assert_eq!(ioapic.accept_unreported_eois([&lapic]), 0);
        let earlier = counting(PERIODIC, false, 300);
        lapic.take_back_timer(&earlier, Duration::from_nanos(300 * 16));
        assert_eq!(ioapic.accept_unreported_eois([&lapic]), 24);
        assert_eq!(ioapic.check_eois(&[lapic]), Ok(()));
    }

    #[test]
    fn a_timer_can_be_taken_back() {
        // Mode, both values earlier, the time in steps, both values now and in the result.
        let cases = [
            (ONE_SHOT, (false, 300), 100, (false, 200), (false, 300)),
            // KVM has not requested the interrupt, or it has.
            (ONE_SHOT, (false, 300), 900, (false, 0), (false, 300)),
            (ONE_SHOT, (false, 300), 900, (true, 0), (false, 300)),
            (PERIODIC, (false, 300), 900, (false, 0), (false, 300)),
            (PERIODIC, (false, 300), 900, (true, 400), (false, 300)),
            (PERIODIC, (false, 300), 300, (true, 1000), (false, 300)),
            // An older request belongs to the guest.
            (PERIODIC, (true, 300), 900, (true, 400), (true, 300)),
            // The timer has not ended, so a device has sent this.
            (PERIODIC, (false, 300), 299, (true, 1), (true, 300)),
            // It had ended before.
            (ONE_SHOT, (false, 0), 900, (true, 0), (true, 0)),
            (PERIODIC, (false, 0), 900, (false, 0), (false, 0)),
            (PERIODIC, (false, 0), 900, (true, 400), (true, 400)),
        ];
        let masked = (
            PERIODIC | LVT_MASKED,
            (false, 300),
            900,
            (true, 0),
            (true, 300),
        );
        for (mode, earlier, time, now, result) in cases.into_iter().chain([masked]) {
            let state = |(requested, left)| counting(mode, requested, left);
            let mut taken_back = state(now);
            taken_back.take_back_timer(&state(earlier), Duration::from_nanos(time * 16));
            assert_eq!(
                taken_back,
                state(result),
                "{mode:#x} {earlier:?} {time} {now:?}"
            );
        }
        // A part of a step can be the end.
        let mut state = counting(PERIODIC, true, 1);
        state.take_back_timer(
            &counting(PERIODIC, false, 300),
            Duration::from_nanos(299 * 16 + 1),
        );
        assert_eq!(state, counting(PERIODIC, false, 300));
    }
}
