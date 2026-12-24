use super::*;
use crate::device_state::random_numbers;

/// 2026-12-24 08:54:31, a Thursday, and 0.25 s.
const NOW: i128 = 1_798_102_471_250_000_000;
const MS: i128 = 1_000_000;
const DIVIDER_RESET: u8 = 0x70;

fn new() -> Registers {
    Registers::new(Battery {
        offset: 0,
        memory: [0; 128],
    })
}

impl Registers {
    fn get(&mut self, index: u8, now: i128) -> u8 {
        self.index = index;
        self.read(now)
    }

    fn set(&mut self, index: u8, value: u8, now: i128) {
        self.index = index;
        self.write(value, now);
    }

    fn get_time(&mut self, now: i128) -> TimeBytes {
        TIME.map(|index| self.get(index, now))
    }

    fn set_time(&mut self, bytes: TimeBytes, now: i128) {
        for (index, byte) in TIME.into_iter().zip(bytes) {
            self.set(index, byte, now);
        }
    }
}

#[test]
fn the_clock_starts_with_the_time_of_the_host_in_utc() {
    let mut clock = new();
    let time = [0x31, 0x54, 0x08, 5, 0x24, 0x12, 0x26, 0x20];
    assert_eq!(clock.get_time(NOW), time);
    let later = [0x02, 0x00, 0x00, 6, 0x01, 0x01, 0x27, 0x20];
    let seconds = 7 * 86_400 + 15 * 3600 + 5 * 60 + 31;
    assert_eq!(clock.get_time(NOW + seconds * SECOND), later);
    assert_eq!(clock.get(A, NOW), 0x26);
    assert_eq!(clock.get(B, NOW), 0x02, "BCD and 24 hours");
    assert_eq!([clock.get(C, NOW), clock.get(D, NOW)], [0, 0x80]);
}

#[test]
fn dates_follow_the_calendar() {
    // Every day of the years 0 to 9999, counted without the formulas.
    let mut days = -719_528; // 0000-01-01
    let mut weekday = 7; // a Saturday
    for year in 0..10_000 {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let february = if leap { 29 } else { 28 };
        let lengths = [31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        for (month, len) in (1..).zip(lengths) {
            for day in 1..=len {
                let bytes = encode(days * DAY, B_24_HOURS | B_BINARY);
                let [y, c] = [year % 100, year / 100].map(|v| v as u8);
                assert_eq!(bytes, [0, 0, 0, weekday, day, month, y, c]);
                assert_eq!(decode(bytes, B_24_HOURS | B_BINARY), Some(days * DAY));
                days += 1;
                weekday = weekday % 7 + 1;
            }
            let mut after = encode((days - 1) * DAY, B_24_HOURS | B_BINARY);
            after[4] += 1;
            assert_eq!(decode(after, B_24_HOURS | B_BINARY), None, "{after:?}");
        }
    }
    assert_eq!(encode(days * DAY, B_BINARY)[6..], [0, 0], "the year 10000");
    assert_eq!(encode(-719_529 * DAY, B_BINARY)[6..], [99, 99]);
}

#[test]
fn register_b_selects_the_format() {
    let mut clock = new();
    let hours = |hour: i128| NOW + (hour - 8) * 3600 * SECOND;
    for (hour, expected) in [
        (0, [0x00, 0, 0x12, 12]),
        (1, [0x01, 1, 0x01, 1]),
        (11, [0x11, 11, 0x11, 11]),
        (12, [0x12, 12, 0x92, 0x8c]),
        (13, [0x13, 13, 0x81, 0x81]),
        (23, [0x23, 23, 0x91, 0x8b]),
    ] {
        for (b, expected) in [2, 6, 0, 4].into_iter().zip(expected) {
            clock.set(B, b, NOW);
            assert_eq!(clock.get(4, hours(hour)), expected, "{hour} with {b}");
            assert_eq!(clock.get(B, NOW), b);
            // The same byte sets this hour.
            let mut other = new();
            other.set(B, b, hours(5));
            other.set(4, expected, hours(5));
            other.set(B, 2 | 4, hours(5));
            assert_eq!(other.get(4, hours(5)), hour as u8, "{hour} with {b}");
        }
    }
    clock.set(B, B_24_HOURS | B_BINARY, NOW);
    assert_eq!(clock.get_time(NOW), [31, 54, 8, 5, 24, 12, 26, 20]);
}

#[test]
fn every_byte_is_checked() {
    // In a month with 31 days: the valid numbers of each register.
    let ranges = [
        (0, 59),
        (0, 59),
        (0, 23),
        (0, 255),
        (1, 31),
        (1, 12),
        (0, 99),
        (0, 99),
    ];
    for (i, (min, max)) in ranges.into_iter().enumerate() {
        for byte in 0..=255u8 {
            let decimal = format!("{byte:x}").parse::<u8>().ok();
            for (b, number) in [(B_BINARY, Some(byte)), (0, decimal)] {
                let mut bytes = [1; 8];
                bytes[i] = byte;
                let valid = i == 3 || number.is_some_and(|n| (min..=max).contains(&n));
                let result = decode(bytes, b | B_24_HOURS);
                assert_eq!(result.is_some(), valid, "register {i}, {byte:#x}");
            }
        }
    }
    for byte in 0..=255u8 {
        let valid = (1..=12).contains(&(byte & 0x7f));
        let result = decode([1, 1, byte, 1, 1, 1, 1, 1], B_BINARY);
        assert_eq!(result.is_some(), valid, "hour {byte:#x}");
    }
}

#[test]
fn a_time_from_the_guest_is_kept_as_a_difference() {
    let mut clock = new();
    // The sequence of the data sheet.
    clock.set(B, B_SET | B_24_HOURS, NOW);
    let leap_day = [0x58, 0x59, 0x23, 3, 0x29, 0x02, 0x28, 0x20];
    clock.set_time(leap_day, NOW);
    assert_eq!(clock.get_time(NOW + 100 * SECOND), leap_day, "stopped");
    let start = NOW + 100 * SECOND;
    clock.set(B, B_24_HOURS, start);
    assert_eq!(clock.get_time(start), leap_day);
    // The seconds still begin when they did before: 750 ms from now.
    assert_eq!(clock.get(0, start + 749 * MS), 0x58);
    assert_eq!(clock.get(0, start + 750 * MS), 0x59);
    let march = [0x00, 0x00, 0x00, 4, 0x01, 0x03, 0x28, 0x20];
    assert_eq!(clock.get_time(start + 2 * SECOND), march);
    // It continues with the clock of the host.
    let offset = clock.battery.offset;
    clock.get_time(start + 1_000_000 * SECOND);
    assert_eq!(clock.battery.offset, offset);
    assert_eq!(offset % SECOND, 0);
}

#[test]
fn looking_at_stopped_registers_loses_no_time() {
    let mut clock = new();
    clock.set(B, B_SET | B_24_HOURS, NOW);
    assert_eq!(clock.get(0, NOW + 10 * SECOND), 0x31);
    // The format changes with the bit, even now.
    clock.set(B, B_SET | B_24_HOURS | B_BINARY, NOW + 10 * SECOND);
    assert_eq!(clock.get(0, NOW + 10 * SECOND), 31);
    clock.set(B, B_24_HOURS, NOW + 10 * SECOND);
    assert_eq!(clock.get(0, NOW + 10 * SECOND), 0x41);
    assert_eq!(clock.battery.offset, 0);
}

#[test]
fn the_first_update_comes_half_a_second_after_a_divider_reset() {
    // The sequence of Linux, which ends with register A.
    let mut clock = new();
    clock.set(B, B_SET | B_24_HOURS, NOW);
    clock.set(A, DIVIDER_RESET, NOW);
    let time = [0x59, 0x59, 0x23, 6, 0x31, 0x12, 0x99, 0x19];
    clock.set_time(time, NOW);
    clock.set(B, B_24_HOURS, NOW);
    let start = NOW + 3 * SECOND;
    assert_eq!(clock.get_time(start), time, "still stopped");
    clock.set(A, A_INITIAL, start);
    assert_eq!(clock.get_time(start + 499 * MS), time);
    let next = [0x00, 0x00, 0x00, 7, 0x01, 0x01, 0x00, 0x20];
    assert_eq!(clock.get_time(start + 500 * MS), next);

    // The other order, and no new time. The clock really stood still.
    for a_first in [false, true] {
        let mut clock = new();
        clock.set(A, DIVIDER_RESET, NOW);
        clock.set(B, B_SET | B_24_HOURS, NOW);
        let steps = [(A, A_INITIAL), (B, B_24_HOURS)];
        let start = NOW + 47 * SECOND;
        clock.set(
            steps[usize::from(!a_first)].0,
            steps[usize::from(!a_first)].1,
            start,
        );
        assert_eq!(clock.get(0, start), 0x31);
        clock.set(
            steps[usize::from(a_first)].0,
            steps[usize::from(a_first)].1,
            start,
        );
        assert_eq!(clock.get(0, start + 499 * MS), 0x31, "{a_first}");
        assert_eq!(clock.get(0, start + 500 * MS), 0x32, "{a_first}");
    }
}

#[test]
fn updates_are_announced() {
    let mut clock = new();
    let update = NOW + 750 * MS;
    let in_progress = |clock: &mut Registers, now| clock.get(A, now) == 0xa6;
    assert!(!in_progress(&mut clock, update - 244_142));
    // At least 244 microseconds before, until the registers have changed.
    assert!(in_progress(&mut clock, update - 244_141));
    assert!(in_progress(&mut clock, update - 1));
    assert_eq!(clock.get(0, update - 1), 0x31);
    assert!(!in_progress(&mut clock, update));
    assert_eq!(clock.get(0, update), 0x32);

    clock.set(B, B_SET | B_24_HOURS, NOW);
    assert!(!in_progress(&mut clock, update - 1), "no update comes");
    clock.set(B, B_24_HOURS, NOW);
    assert!(in_progress(&mut clock, update - 1));
    clock.set(A, DIVIDER_RESET, NOW);
    assert_eq!(clock.get(A, update - 1), DIVIDER_RESET);
    // The guest cannot write the bit.
    clock.set(A, 0xa6, NOW);
    assert_eq!(clock.get(A, NOW), 0x26);
}

#[test]
fn a_time_that_is_not_valid_yet_waits_for_the_rest() {
    let mut clock = new();
    // From December 24 to February 28 and then to April 30, byte by byte.
    clock.set(7, 0x30, NOW);
    clock.set(8, 0x02, NOW);
    let waiting = [0x31, 0x54, 0x08, 4, 0x30, 0x02, 0x26, 0x20];
    assert_eq!(clock.get_time(NOW + 5 * SECOND), waiting);
    clock.set(8, 0x04, NOW + 5 * SECOND);
    let april = [0x32, 0x54, 0x08, 5, 0x30, 0x04, 0x26, 0x20];
    assert_eq!(clock.get_time(NOW + 6 * SECOND), april);
    // The day of the week follows from the date, whatever the guest writes.
    clock.set(6, 0xff, NOW + 6 * SECOND);
    assert_eq!(clock.get_time(NOW + 6 * SECOND), april);
    // An invalid time does not change the difference to the host.
    let offset = clock.battery.offset;
    clock.set(0, 0x60, NOW);
    assert_eq!(clock.get(0, NOW + 5 * SECOND), 0x60);
    assert_eq!(clock.battery.offset, offset);
}

#[test]
fn other_registers_are_memory() {
    let mut clock = new();
    let special = |i: u8| TIME.contains(&i) || (A..=D).contains(&i);
    let memory: Vec<_> = (0..128).filter(|i| !special(*i)).collect();
    assert_eq!(memory.len(), 116);
    for &index in &memory {
        assert_eq!(clock.get(index, NOW), 0);
        clock.set(index, !index, NOW);
    }
    for &index in &memory {
        assert_eq!(clock.get(index, NOW), !index);
    }
    assert_eq!(clock.get(0, NOW), 0x31);
    // The status registers cannot be written, and SET turns the update interrupt off.
    clock.set(C, 0xff, NOW);
    clock.set(D, 0xff, NOW);
    assert_eq!([clock.get(C, NOW), clock.get(D, NOW)], [0, 0x80]);
    assert_eq!([clock.get(A, NOW), clock.get(B, NOW)], [0x26, 0x02]);
    for a in 0..=0x7f {
        clock.set(A, a, NOW);
        assert_eq!(clock.get(A, NOW), a);
    }
    clock.set(B, 0xff, NOW);
    assert_eq!(clock.get(B, NOW), 0xef);
}

#[test]
fn ports_select_and_access_registers() {
    let clock = Rtc(Mutex::new(new()));
    let write = |offset, data: &[u8]| assert_eq!(Device::write(&clock, offset, data), None);
    let read = |offset, len| {
        let mut data = vec![0xff; len];
        assert_eq!(Device::read(&clock, offset, &mut data), None);
        data
    };
    // The highest bit of the number does not matter.
    write(0, &[0x50]);
    write(1, &[0x12]);
    write(0, &[0xd0]);
    assert_eq!(read(1, 1), [0x12]);
    assert_eq!(read(0, 1), [0xff], "write-only");
    // Both ports at once.
    write(0, &[0xd1, 0x34]);
    assert_eq!(read(0, 2), [0xff, 0x34]);
    write(0, &[0x50]);
    assert_eq!(read(1, 1), [0x12]);

    write(0, &[CENTURY]);
    assert!(read(1, 1)[0] >= 0x20, "the time comes from the host");
}

#[test]
fn the_clock_can_start_with_an_offset() {
    let now = host_time() / SECOND;
    for offset in [0, 9 * 3600, -5 * 3600, i32::MIN, i32::MAX] {
        let clock = Rtc(Mutex::new(Registers::new(Battery::new(offset))));
        let bytes = TIME.map(|index| {
            let mut data = [0];
            assert_eq!(Device::write(&clock, 0, &[index]), None);
            assert_eq!(Device::read(&clock, 1, &mut data), None);
            data[0]
        });
        let expected = |late| encode(now as i64 + i64::from(offset) + late, B_24_HOURS);
        // The time can go on during the test.
        assert!(
            (0..5).any(|late| bytes == expected(late)),
            "{offset}: {bytes:x?}"
        );
    }
}

#[test]
fn no_sequence_of_accesses_panics() {
    let mut random = random_numbers(0);
    let mut clock = new();
    let mut now = NOW;
    let mut set = 0;
    for _ in 0..300_000 {
        let bits = random();
        // Mostly the registers of the clock, with bytes that are often valid.
        let index = match bits & 7 {
            0 => (bits >> 8) as u8 & 0x7f,
            1 => A,
            2 => B,
            _ => TIME[(bits >> 8) as usize % 8],
        };
        let mask = [0xff, 0x7f, 0x11, 0x33][(bits >> 16) as usize % 4];
        let offset = clock.battery.offset;
        clock.set(index, (bits >> 24) as u8 & mask, now);
        set += u32::from(clock.battery.offset != offset);
        // The host can set its clock too, also to the past.
        now += i128::from(random() as i64) >> (random() % 64);
        for index in 0..128 {
            clock.get(index, now);
        }
        if bits.is_multiple_of(1000) {
            now = NOW;
        }
    }
    assert!(set > 1000, "{set} is too tame");
}

/// Selects a register, and mostly writes a byte to it that is often valid.
fn random_access(clock: &mut Registers, bits: u64, now: i128) {
    let index = match bits & 7 {
        0 => (bits >> 8) as u8 & 0x7f,
        1 => A,
        2 => B,
        _ => TIME[(bits >> 8) as usize % 8],
    };
    let mask = [0xff, 0x7f, 0x11, 0x33][(bits >> 16) as usize % 4];
    clock.index = index;
    if bits & 0x700_0000 != 0 {
        clock.write((bits >> 32) as u8 & mask, now);
    }
}

#[test]
fn a_restored_clock_behaves_like_the_saved_one() {
    let mut kinds = [0; 3];
    for seed in 0..1000 {
        let mut random = random_numbers(seed);
        let mut now = NOW;
        let mut saved = Registers::new(Battery::new(random() as i32));
        for _ in 0..random() % 100 {
            let mut access = random();
            if seed % 2 == 0 {
                // Only registers A and B, so that no incomplete time stays forever.
                access = access & !7 | (1 + (access >> 3 & 1));
            }
            random_access(&mut saved, access, now);
            now += i128::from(random() % (1 << (random() % 40)));
        }
        let state = saved.state(now);
        kinds[match state.time {
            Time::Running => 0,
            Time::Stopped(_) => 1,
            Time::Written(_) => 2,
        }] += 1;
        assert_eq!(state.host_time, now);
        let mut restored = Registers::from_state(&state).unwrap();
        assert_eq!(restored, saved);
        // At any later time, and also if the host is another one whose time is earlier.
        for step in 0..100 {
            let now = now + i128::from(random() as i64 >> (random() % 64));
            assert_eq!(restored.read(now), saved.read(now), "{state:x?}");
            for index in 0..128 {
                assert_eq!(
                    restored.get(index, now),
                    saved.get(index, now),
                    "{index:#x}"
                );
            }
            let access = random();
            random_access(&mut restored, access, now);
            random_access(&mut saved, access, now);
            assert_eq!(restored, saved, "step {step}");
        }
    }
    assert!(kinds.iter().all(|n| *n > 20), "{kinds:?}");
}

/// Unlike all other clocks of the VM.
#[test]
fn a_restored_clock_shows_the_real_time() {
    let mut clock = new();
    clock.set(4, 0x10, NOW); // two hours ahead of the host
    let state = clock.state(NOW);
    let mut restored = Registers::from_state(&state).unwrap();
    let later = NOW + 86_400 * SECOND + 3 * SECOND;
    let time = [0x34, 0x54, 0x10, 6, 0x25, 0x12, 0x26, 0x20];
    assert_eq!(restored.get_time(later), time);
}

#[test]
fn a_state_that_the_clock_can_never_have_is_refused() {
    let good = || {
        let mut clock = new();
        clock.set(0x40, 0x77, NOW);
        clock.state(NOW)
    };
    let limit = i128::from(LIMIT) * SECOND;
    let stopped = |time| {
        move |s: &mut RtcState| {
            s.b |= B_SET;
            s.time = time;
        }
    };
    type Change = Box<dyn Fn(&mut RtcState)>;
    let valid: [Change; 9] = [
        Box::new(|s| s.index = 127),
        Box::new(|s| s.a = 0x2f),
        Box::new(|s| s.b = 0x7f),
        Box::new(stopped(Time::Stopped(-LIMIT))),
        Box::new(stopped(Time::Stopped(LIMIT))),
        Box::new(stopped(Time::Written([0xff; 8]))),
        Box::new(stopped(Time::Written([1; 8]))),
        // The guest has written only a part of the date.
        Box::new(|s| s.time = Time::Written([0, 0, 0, 1, 0x31, 0x02, 0x26, 0x20])),
        Box::new(move |s| (s.offset, s.host_time) = (-limit, limit)),
    ];
    for (i, change) in valid.iter().enumerate() {
        let mut state = good();
        change(&mut state);
        let mut clock = Registers::from_state(&state).unwrap_or_else(|e| panic!("{i}: {e}"));
        assert_eq!(clock.state(state.host_time), state);
        // No arithmetic overflows.
        for index in 0..128 {
            for now in [NOW, i64::MIN.into(), i64::MAX.into()] {
                clock.get(index, now);
            }
        }
        clock.set(B, B_24_HOURS, NOW);
        clock.set_time([1; 8], NOW);
        assert_eq!(clock.get_time(NOW)[..3], [1; 3]);
    }

    let wrong: [(&str, Change); 14] = [
        (
            "number of the selected register",
            Box::new(|s| s.index = 128),
        ),
        ("register A", Box::new(|s| s.a = 0xa6)),
        ("register B", {
            let stop = stopped(Time::Stopped(0));
            Box::new(move |s| {
                stop(s);
                s.b |= B_UPDATE_INTERRUPT;
            })
        }),
        ("time", Box::new(stopped(Time::Running))),
        ("time", Box::new(|s| s.a = DIVIDER_RESET)),
        ("time", Box::new(|s| s.time = Time::Stopped(0))),
        ("time", Box::new(|s| s.time = Time::Written([1; 8]))),
        ("time", Box::new(stopped(Time::Stopped(LIMIT + 1)))),
        ("time", Box::new(stopped(Time::Stopped(i64::MIN)))),
        (
            "difference to the host",
            Box::new(move |s| s.offset = limit + 1),
        ),
        ("difference to the host", Box::new(|s| s.offset = i128::MIN)),
        ("memory", Box::new(|s| s.memory[usize::from(CENTURY)] = 1)),
        ("memory", Box::new(|s| s.memory[usize::from(D)] = 1)),
        ("time of the host", Box::new(|s| s.host_time = i128::MAX)),
    ];
    for (item, change) in wrong {
        let mut state = good();
        change(&mut state);
        let device = "real-time clock";
        assert_eq!(
            Registers::from_state(&state),
            Err(InvalidState { device, item }),
            "{state:x?}"
        );
    }
}

#[test]
fn the_device_gives_and_takes_its_state() {
    let clock = |offset| Rtc(Mutex::new(Registers::new(Battery::new(offset))));
    let saved = clock(5000);
    assert_eq!(Device::write(&saved, 0, &[0x40, 0x77]), None);
    let before = host_time();
    let mut state = saved.state();
    assert!((before..=host_time()).contains(&state.host_time));
    assert_eq!((state.index, state.memory[0x40]), (0x40, 0x77));
    assert_eq!(state.offset, 5000 * SECOND);

    let restored = clock(0);
    restored.set_state(&state).unwrap();
    let same = |a: &Rtc, b: &Rtc| *a.0.lock().unwrap() == *b.0.lock().unwrap();
    assert!(same(&restored, &saved));
    // After an error, nothing has changed.
    state.offset = 0;
    state.index = 0x80;
    restored.set_state(&state).unwrap_err();
    assert!(same(&restored, &saved));
}
