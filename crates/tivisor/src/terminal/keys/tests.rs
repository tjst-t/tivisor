use super::*;

const SECOND: Duration = Duration::from_secs(1);

/// What the guest gets, and what the user wants, if everything arrives at once.
fn read(input: &[u8]) -> (Vec<u8>, Wishes) {
    let mut guest = Vec::new();
    let wishes = Keys::new().read(input, Instant::now(), &mut guest);
    (guest, wishes)
}

fn wishes(leave: bool, help: bool) -> Wishes {
    Wishes { leave, help }
}

/// The bytes of keys, what the guest gets, and what the user wants.
type Case<'a> = (&'a [u8], &'a [u8], Wishes);

#[test]
fn only_the_key_after_the_prefix_is_for_this_program() {
    let (none, leave, help) = (
        wishes(false, false),
        wishes(true, false),
        wishes(false, true),
    );
    let every_other: Vec<u8> = (0..=255).filter(|&b| b != PREFIX).collect();
    let cases: &[Case<'_>] = &[
        (&every_other, &every_other, none),
        (b"q\x03\x1a\x1c\x04?", b"q\x03\x1a\x1c\x04?", none),
        (b"ab\x1dqcd", b"ab", leave),
        (b"a\x1d\x1dq", b"a\x1dq", none),
        (b"\x1d\x1d\x1dq", b"\x1d", leave),
        (b"a\x1d?b", b"ab", help),
        (b"\x1dxy", b"y", help),
        (b"\x1dQq", b"q", help),
        (b"\x1d\x03q", b"q", help),
        // Arrows, the function keys of several terminals, and keys with Alt or Ctrl.
        (b"\x1d\x1b[Aq", b"q", help),
        (b"\x1d\x1bOAq", b"q", help),
        (b"\x1d\x1bO5Aq", b"q", help),
        (b"\x1d\x1bO1;5Aq", b"q", help),
        (b"\x1d\x1bO\xe6\xbc\xa2q", b"q", help),
        (b"\x1d\x1b[1;5Cq", b"q", help),
        (b"\x1d\x1b[15~q", b"q", help),
        (b"\x1d\x1b[[Aq", b"q", help),
        (b"\x1d\x1bxq", b"q", help),
        (b"\x1d\x1b\x1b[Aq", b"q", help),
        (b"\x1d\x1b\xc3\xa9q", b"q", help),
        // Other characters.
        (b"\x1d\xc3\xa9q", b"q", help),
        ("\u{1d}漢q".as_bytes(), b"q", help),
        ("\u{1d}𠮷q".as_bytes(), b"q", help),
        // Those that are cut short, or start in the middle.
        (b"\x1d\xe6q", b"q", help),
        (b"\x1d\xe6\xbcq", b"q", help),
        (b"\x1d\x80\x80", b"\x80", help),
        (b"\x1d\xffq", b"q", help),
        (b"\x1d\x1b[1\rq", b"\rq", help),
        // The way out works after all of them.
        (b"\x1d\x1b\x1dqz", b"", wishes(true, true)),
        (b"\x1d\x1b[\x1dqz", b"", wishes(true, true)),
        (b"\x1d\x1bO\x1dqz", b"", wishes(true, true)),
        (b"\x1d\xe6\x1dqz", b"", wishes(true, true)),
        (b"\x1d?\x1dqz", b"", wishes(true, true)),
    ];
    for &(input, guest, wishes) in cases {
        assert_eq!(read(input), (guest.to_vec(), wishes), "{input:x?}");
        // In two parts, and every byte alone.
        let parts = (0..input.len()).map(|i| vec![&input[..i], &input[i..]]);
        for parts in parts.chain([input.chunks(1).collect()]) {
            let (mut keys, now) = (Keys::new(), Instant::now());
            let (mut all, mut last) = (Vec::new(), Wishes::default());
            for part in &parts {
                let new = keys.read(part, now, &mut all);
                last.help |= new.help;
                if new.leave {
                    last.leave = true;
                    break;
                }
            }
            assert_eq!((all, last), (guest.to_vec(), wishes), "{parts:x?}");
        }
    }
}

#[test]
fn a_new_key_begins_after_a_gap() {
    for first in [&b"\x1d\x1b"[..], b"\x1d\x1b[", b"\x1d\x1bO", b"\x1d\xe6"] {
        for (gap, guest) in [(KEY_TIME, &b"A"[..]), (KEY_TIME / 2, b"")] {
            // The last case is not a part of the character.
            let guest = if first.ends_with(b"\xe6") {
                b"A"
            } else {
                guest
            };
            let (mut keys, now, mut all) = (Keys::new(), Instant::now(), Vec::new());
            assert!(keys.read(first, now, &mut all).help);
            assert_eq!(keys.read(b"A", now + gap, &mut all), Wishes::default());
            assert_eq!(all, guest, "{first:x?} {gap:?}");
        }
    }
    // The time counts from the last byte.
    let (mut keys, now, mut all) = (Keys::new(), Instant::now(), Vec::new());
    for (i, byte) in b"\x1d\x1b[1;5C".iter().enumerate() {
        let now = now + KEY_TIME / 2 * i as u32;
        keys.read(&[*byte], now, &mut all);
    }
    assert_eq!(all, b"");
}

#[test]
fn the_help_comes_once_if_no_key_follows() {
    let (mut keys, now, mut guest) = (Keys::new(), Instant::now(), Vec::new());
    assert_eq!(keys.time_until_help(now), None);
    assert!(!keys.needs_help(now + SECOND));
    keys.read(b"a\x1d", now, &mut guest);
    assert_eq!(keys.time_until_help(now), Some(SECOND));
    let nearly = now + SECOND * 3 / 4;
    assert_eq!(keys.time_until_help(nearly), Some(SECOND / 4));
    assert!(!keys.needs_help(nearly));
    assert_eq!(keys.time_until_help(now + SECOND * 2), Some(Duration::ZERO));
    assert!(keys.needs_help(now + SECOND));
    assert!(!keys.needs_help(now + SECOND * 2));
    assert_eq!(keys.time_until_help(now + SECOND * 2), None);
    // It still waits for the key.
    let wishes = keys.read(b"q", now + SECOND * 60, &mut guest);
    assert!(wishes.leave);
    assert_eq!(guest, b"a");

    // Not after the key.
    let mut keys = Keys::new();
    keys.read(b"\x1d\x1d", now, &mut guest);
    assert_eq!(keys.time_until_help(now), None);
    keys.read(b"\x1d\x1b", now, &mut guest);
    assert!(!keys.needs_help(now + SECOND));
}
