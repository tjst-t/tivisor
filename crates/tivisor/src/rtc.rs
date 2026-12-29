//! The real-time clock and its battery-backed memory (S-T6, S-F2).
//!
//! The registers follow the data sheet of the MC146818, at the ports that PCs use. The
//! clock follows the time of the host in UTC. When the guest sets it, only the difference
//! to the host changes. There are no interrupts, so the flags in register C stay 0.
//!
//! A restored VM has the same difference to the host as before. Its clock therefore shows the
//! real time, although the other clocks continue from the moment of the save (D-7).

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::bus::{BusEditor, BusError, ConfigChange, Device};
use crate::device_state::InvalidState;
use crate::saved::format::{codes, record};

/// Port that selects a register. The next port accesses that register.
pub(crate) const PORT: u16 = 0x70;
pub(crate) const PORTS: u8 = 2;
/// Register with the first two digits of the year. The data sheet has none, so the ACPI
/// tables tell it to the guest.
pub(crate) const CENTURY: u8 = 0x32;

/// The registers of the time, in the order of [`TimeBytes`].
const TIME: [u8; 8] = [0, 2, 4, 6, 7, 8, 9, CENTURY];
const A: u8 = 0x0a;
const B: u8 = 0x0b;
const C: u8 = 0x0c;
const D: u8 = 0x0d;
/// Tells firmware what kind of restart this is. It is ordinary memory for the device.
const RESTART_KIND: u8 = 0x0f;

const A_UPDATE_IN_PROGRESS: u8 = 1 << 7;
/// The divider is held in reset if both bits are set. Its other values choose
/// frequencies and tests, which make no difference here.
const A_DIVIDER_RESET: u8 = 0b11 << 5;
/// A 32.768 kHz crystal, and the usual rate of the periodic interrupt.
const A_INITIAL: u8 = 0x26;

const B_24_HOURS: u8 = 1 << 1;
const B_BINARY: u8 = 1 << 2;
const B_UPDATE_INTERRUPT: u8 = 1 << 4;
/// Stops updates, so that the guest can set the time.
const B_SET: u8 = 1 << 7;

/// The battery is good and the time is valid.
const D_VALID: u8 = 1 << 7;

const HOUR_PM: u8 = 1 << 7;

const SECOND: i128 = 1_000_000_000;
/// How long before an update the guest is warned: 8 cycles of the crystal. A guest that
/// sees no warning has this much time to read all registers.
const WARNING: i128 = 244_141;

const DAY: i64 = 24 * 60 * 60;
const DAYS_IN_400_YEARS: i64 = 400 * 365 + 97;

/// The time registers: seconds, minutes, hours, day of the week, day, month, year and
/// century.
type TimeBytes = [u8; TIME.len()];

/// The highest possible distance of any time to 1970 or to the host, in seconds. A guest can
/// set the years 0 to 9999, and this is twice as much.
const LIMIT: i64 = 20_000 * 366 * DAY;

/// Days from 1970-01-01 to the first day of the month.
fn days_before(year: i64, month: i64) -> i64 {
    // Count years from March, so that a leap day is the last day of its year.
    let (year, month) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let leap_days = year.div_euclid(4) - year.div_euclid(100) + year.div_euclid(400);
    // The months from March on have 31, 30, 31, 30, 31 days, over and over.
    let days = year * 365 + leap_days + (month * 153 + 2) / 5;
    days - 719_468 // 1970-01-01, counted from 0000-03-01
}

/// The year, month and day that is `days` after 1970-01-01.
pub(crate) fn date(days: i64) -> (i64, i64, i64) {
    // This year or the next one is right, and the same holds for the month.
    let mut year = 1970 + (days * 400).div_euclid(DAYS_IN_400_YEARS) - 1;
    while days_before(year + 1, 1) <= days {
        year += 1;
    }
    let mut month = 1;
    while month < 12 && days_before(year, month + 1) <= days {
        month += 1;
    }
    (year, month, days - days_before(year, month) + 1)
}

/// The registers for a number of seconds since 1970, in the format that register B
/// selects.
fn encode(seconds: i64, b: u8) -> TimeBytes {
    let days = seconds.div_euclid(DAY);
    let time = seconds.rem_euclid(DAY);
    let (year, month, day) = date(days);
    // The registers have room for four digits.
    let year = year.rem_euclid(10_000);
    let number = |value: i64| {
        let value = value as u8;
        if b & B_BINARY != 0 {
            value
        } else {
            ((value / 10) << 4) | (value % 10)
        }
    };
    let hour = time / 3600;
    let hour = if b & B_24_HOURS != 0 {
        number(hour)
    } else {
        let pm = if hour >= 12 { HOUR_PM } else { 0 };
        number((hour + 11) % 12 + 1) | pm
    };
    [
        number(time % 60),
        number(time / 60 % 60),
        hour,
        number((days + 4).rem_euclid(7) + 1), // 1970-01-01 was a Thursday, and Sunday is 1
        number(day),
        number(month),
        number(year % 100),
        number(year / 100),
    ]
}

/// The opposite of [`encode`], or `None` if this is no valid time. The day of the week is
/// ignored, because it follows from the date.
fn decode(bytes: TimeBytes, b: u8) -> Option<i64> {
    let number = |byte: u8, min: i64, max: i64| {
        let value = if b & B_BINARY != 0 {
            byte
        } else if byte & 0x0f < 10 && byte >> 4 < 10 {
            (byte >> 4) * 10 + (byte & 0x0f)
        } else {
            return None;
        };
        let value = i64::from(value);
        (min..=max).contains(&value).then_some(value)
    };
    let [second, minute, hour, _, day, month, year, century] = bytes;
    let hour = if b & B_24_HOURS != 0 {
        number(hour, 0, 23)?
    } else {
        let pm = if hour & HOUR_PM != 0 { 12 } else { 0 };
        number(hour & !HOUR_PM, 1, 12)? % 12 + pm
    };
    let year = number(century, 0, 99)? * 100 + number(year, 0, 99)?;
    let month = number(month, 1, 12)?;
    let start = days_before(year, month);
    let next = match month {
        12 => days_before(year + 1, 1),
        _ => days_before(year, month + 1),
    };
    let days = start + number(day, 1, next - start)? - 1;
    Some(days * DAY + hour * 3600 + number(minute, 0, 59)? * 60 + number(second, 0, 59)?)
}

/// What the time registers contain. The bytes are seconds, minutes, hours, day of the week,
/// day, month, year and century, in the format that register B selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Time {
    /// The time of the host plus the offset.
    Running,
    /// The guest has stopped updates. The registers keep this many seconds since 1970.
    Stopped(i64),
    /// Bytes from the guest that do not count yet, because updates are stopped or because
    /// they are no valid time. A date can be invalid until all of it is written.
    Written([u8; 8]),
}

codes!(Time: u8 as "whether the clock runs" {
    Running = 1,
    Stopped(seconds: i64) = 2,
    Written(bytes: [u8; 8]) = 3,
});

/// The part with a battery. It has to survive a reset of the VM (S-L3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Battery {
    /// Guest time minus host time, in nanoseconds.
    offset: i128,
    /// All other registers. The places of those above are not used.
    memory: [u8; 128],
}

impl Battery {
    /// A new battery. The clock is `offset` seconds ahead of the host.
    pub(crate) fn new(offset: i32) -> Self {
        Self {
            offset: i128::from(offset) * SECOND,
            memory: [0; 128],
        }
    }

    #[cfg(test)]
    pub(crate) fn set_for_test(&mut self, index: u8, value: u8) {
        self.memory[usize::from(index)] = value;
    }
}

/// The state of the clock, for saving and restoring a VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtcState {
    /// Number of the selected register, without the bit that masks NMIs.
    pub index: u8,
    /// Register A, without the bit for an update in progress.
    pub a: u8,
    /// Register B.
    pub b: u8,
    /// The registers of the time.
    pub time: Time,
    /// Guest time minus host time, in nanoseconds.
    pub offset: i128,
    /// The memory with a battery. The places of the clock's own registers are 0.
    pub memory: [u8; 128],
    /// The time of the host when the state was taken, in nanoseconds since 1970. The clock
    /// does not need it. It tells how much time has passed since then.
    pub host_time: i128,
}

record!(RtcState {
    index: u8,
    a: u8,
    b: u8,
    time: Time,
    offset: i128,
    memory: [u8; 128],
    host_time: i128,
} check |state: &RtcState| Registers::from_state(state).map(drop));

/// The registers. `now` is always the time of the host, in nanoseconds since
/// 1970.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Registers {
    battery: Battery,
    index: u8,
    a: u8,
    b: u8,
    time: Time,
}

impl Registers {
    fn new(battery: Battery) -> Self {
        Self {
            battery,
            index: 0,
            a: A_INITIAL,
            b: B_24_HOURS,
            time: Time::Running,
        }
    }

    fn state(&self, now: i128) -> RtcState {
        // Names all fields, so that none can be forgotten.
        let Self {
            battery: Battery { offset, memory },
            index,
            a,
            b,
            time,
        } = self;
        RtcState {
            index: *index,
            a: *a,
            b: *b,
            time: *time,
            offset: *offset,
            memory: *memory,
            host_time: now,
        }
    }

    fn from_state(state: &RtcState) -> Result<Self, InvalidState> {
        // Names all fields, so that none can be forgotten.
        let &RtcState {
            index,
            a,
            b,
            time,
            offset,
            memory,
            host_time,
        } = state;
        let registers = Self {
            battery: Battery { offset, memory },
            index,
            a,
            b,
            time,
        };
        let limit = i128::from(LIMIT) * SECOND;
        let stopped = registers.stopped();
        let time_fits = match time {
            Time::Running => !stopped,
            Time::Stopped(seconds) => stopped && (-LIMIT..=LIMIT).contains(&seconds),
            // While the clock runs, a valid time takes effect at once.
            Time::Written(bytes) => stopped || decode(bytes, b).is_none(),
        };
        let own = |i: &u8| TIME.contains(i) || (A..=D).contains(i);
        InvalidState::check(
            "real-time clock",
            &[
                (index < 128, "number of the selected register"),
                (a & A_UPDATE_IN_PROGRESS == 0, "register A"),
                (b & B_SET == 0 || b & B_UPDATE_INTERRUPT == 0, "register B"),
                (time_fits, "time"),
                ((-limit..=limit).contains(&offset), "difference to the host"),
                (
                    (0..128).filter(own).all(|i| memory[usize::from(i)] == 0),
                    "memory",
                ),
                ((-limit..=limit).contains(&host_time), "time of the host"),
            ],
        )?;
        Ok(registers)
    }

    /// Reads the selected register.
    fn read(&self, now: i128) -> u8 {
        if let Some(i) = TIME.iter().position(|r| *r == self.index) {
            return self.time_bytes(now)[i];
        }
        match self.index {
            A => {
                let phase = (now + self.battery.offset).rem_euclid(SECOND);
                let update_soon = !self.stopped() && phase >= SECOND - WARNING;
                self.a | if update_soon { A_UPDATE_IN_PROGRESS } else { 0 }
            }
            B => self.b,
            C => 0,
            D => D_VALID,
            index => self.battery.memory[usize::from(index)],
        }
    }

    /// Writes the selected register.
    fn write(&mut self, value: u8, now: i128) {
        if let Some(i) = TIME.iter().position(|r| *r == self.index) {
            let mut bytes = self.time_bytes(now);
            bytes[i] = value;
            self.time = Time::Written(bytes);
            self.update_time(now);
            return;
        }
        match self.index {
            A => {
                let was_reset = self.divider_reset();
                self.a = value & !A_UPDATE_IN_PROGRESS;
                if was_reset && !self.divider_reset() {
                    // The first update comes half a second later.
                    let seconds = match self.time {
                        Time::Stopped(seconds) => seconds,
                        _ => self.running_seconds(now),
                    };
                    self.battery.offset = i128::from(seconds) * SECOND + SECOND / 2 - now;
                }
                self.update_time(now);
            }
            B => {
                self.b = value;
                if value & B_SET != 0 {
                    self.b &= !B_UPDATE_INTERRUPT;
                }
                self.update_time(now);
            }
            C | D => {}
            index => self.battery.memory[usize::from(index)] = value,
        }
    }

    fn divider_reset(&self) -> bool {
        self.a & A_DIVIDER_RESET == A_DIVIDER_RESET
    }

    /// Whether the guest has stopped updates.
    fn stopped(&self) -> bool {
        self.b & B_SET != 0 || self.divider_reset()
    }

    /// Seconds since 1970 for a guest that lets the clock run.
    fn running_seconds(&self, now: i128) -> i64 {
        (now + self.battery.offset).div_euclid(SECOND) as i64
    }

    fn time_bytes(&self, now: i128) -> TimeBytes {
        match self.time {
            Time::Running => encode(self.running_seconds(now), self.b),
            Time::Stopped(seconds) => encode(seconds, self.b),
            Time::Written(bytes) => bytes,
        }
    }

    /// Stops or continues the clock after a register has changed. A time from the guest
    /// takes effect here, and does not move the start of the next second.
    fn update_time(&mut self, now: i128) {
        let running = self.running_seconds(now);
        self.time = match self.time {
            Time::Running if self.stopped() => Time::Stopped(running),
            // The guest has only looked at the time, so none is lost.
            Time::Stopped(_) if !self.stopped() => Time::Running,
            Time::Written(bytes) if !self.stopped() => match decode(bytes, self.b) {
                Some(seconds) => {
                    self.battery.offset += i128::from(seconds - running) * SECOND;
                    Time::Running
                }
                None => return,
            },
            _ => return,
        };
    }
}

/// The real-time clock of a VM.
pub struct Rtc(Mutex<Registers>);

impl fmt::Debug for Rtc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rtc").finish_non_exhaustive()
    }
}

impl Rtc {
    /// Creates a clock and makes it available to the guest. It is `offset` seconds ahead
    /// of the host, whose time is in UTC. Every VM needs this once, because the ACPI
    /// tables describe it.
    ///
    /// The result is needed only to save and restore the clock.
    pub fn attach(editor: &mut BusEditor, offset: i32) -> Result<Arc<Self>, BusError> {
        Self::attach_with(editor, Battery::new(offset))
    }

    /// As `attach`, but continues with a battery from [`Self::battery_after_reset`].
    pub(crate) fn attach_with(
        editor: &mut BusEditor,
        battery: Battery,
    ) -> Result<Arc<Self>, BusError> {
        let device = Arc::new(Self(Mutex::new(Registers::new(battery))));
        editor.add_ports(PORT, PORTS.into(), Arc::<Self>::clone(&device))?;
        Ok(device)
    }

    /// Takes the state while all vCPUs are stopped.
    pub fn state(&self) -> RtcState {
        let registers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        registers.state(host_time())
    }

    /// Continues with a state, before any vCPU has run.
    pub fn set_state(&self, state: &RtcState) -> Result<(), InvalidState> {
        let registers = Registers::from_state(state)?;
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = registers;
        Ok(())
    }

    /// What the next VM begins with (S-L3). No vCPU may use the device any more.
    pub(crate) fn battery_after_reset(&self) -> Battery {
        let registers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut battery = registers.battery.clone();
        battery.memory[usize::from(RESTART_KIND)] = 0;
        battery
    }
}

/// The time of the host in nanoseconds since 1970.
fn host_time() -> i128 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(time) => time.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    }
}

impl Device for Rtc {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        let registers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // The selected register cannot be read back.
        if let Some(byte) = (offset..)
            .zip(data)
            .find_map(|(o, b)| (o == 1).then_some(b))
        {
            *byte = registers.read(host_time());
        }
        None
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        let mut registers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // A write of 16 bits selects a register and then writes to it.
        for (port, &byte) in (offset..).zip(data) {
            match port {
                // The highest bit masks NMIs on PCs and is not part of the number.
                0 => registers.index = byte & 0x7f,
                _ => registers.write(byte, host_time()),
            }
        }
        None
    }
}

#[cfg(test)]
mod tests;
