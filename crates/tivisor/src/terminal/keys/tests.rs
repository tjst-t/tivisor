use super::*;
use crate::device_state::random_numbers;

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
        // A pasted text is one key.
        (b"\x1d\x1b[200~one\rtwo\r\x1b[201~q", b"q", help),
        (b"\x1d\x1b[200~\x1b[201~q", b"q", help),
        (b"\x1d\x1b\x1b[200~one\r\x1b[201~q", b"q", help),
        (b"\x1d\x1b[200~a\x1b[20\x1b[201\x1b\x1b[201~q", b"q", help),
        (b"\x1d\x1b[200~\x1dq\x1d\x1d\x1b[201~q", b"q", help),
        (b"\x1d\x1b[200~a\x1b[201~\x1dqz", b"", wishes(true, true)),
        (b"\x1d\x1b[200~one\rtwo\r", b"", help),
        // Only with this mark, and only after Ctrl+].
        (b"\x1d\x1b[201~q", b"q", help),
        (b"\x1d\x1b[20~q", b"q", help),
        (b"\x1d\x1b[2000~q", b"q", help),
        (b"\x1d\x1b[100~q", b"q", help),
        (b"\x1d\x1b[200;1~q", b"q", help),
        (b"\x1d\x1b[200Aq", b"q", help),
        (b"\x1b[200~a\r\x1b[201~", b"\x1b[200~a\r\x1b[201~", none),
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
    // The specification has these times.
    assert_eq!((KEY_GAP, PASTE_GAP), (SECOND / 10, SECOND));
    for (first, gap, is_character) in [
        (&b"\x1d\x1b"[..], KEY_GAP, false),
        (b"\x1d\x1bO", KEY_GAP, false),
        (b"\x1d\x1b[[", KEY_GAP, false),
        (b"\x1d\xe6", KEY_GAP, true),
        (b"\x1d\x1b[", PASTE_GAP, false),
        (b"\x1d\x1b[20", PASTE_GAP, false),
        (b"\x1d\x1b[200~text\x1b[2", PASTE_GAP, false),
    ] {
        for is_over in [true, false] {
            let (mut keys, now, mut all) = (Keys::new(), Instant::now(), Vec::new());
            assert!(keys.read(first, now, &mut all).help);
            assert_eq!(keys.timeout(now), Some(gap));
            let end = now + if is_over { gap } else { gap * 3 / 4 };
            let left = if is_over { Duration::ZERO } else { gap / 4 };
            assert_eq!(keys.timeout(end), Some(left));
            assert!(!keys.handle_timeout(end), "the help was shown");
            assert_eq!(keys.timeout(end).is_none(), is_over);
            assert_eq!(keys.read(b"A", end, &mut all), Wishes::default());
            // An `A` is never a part of the character.
            let guest = if is_over || is_character {
                &b"A"[..]
            } else {
                b""
            };
            assert_eq!(all, guest, "{first:x?} {is_over}");
        }
    }
    // The time counts from the last byte.
    let (mut keys, now, mut all) = (Keys::new(), Instant::now(), Vec::new());
    for (i, byte) in b"\x1d\x1bO1;5C".iter().enumerate() {
        let now = now + KEY_GAP / 2 * i as u32;
        assert!(!keys.handle_timeout(now));
        keys.read(&[*byte], now, &mut all);
    }
    assert_eq!(all, b"");
    // Input that was there in time belongs to the key, although this process was slow.
    keys.read(b"\x1d\x1b", now, &mut all);
    keys.read(b"[200~text\r", now + SECOND * 60, &mut all);
    keys.read(b"text\r\x1b[201~", now + SECOND * 120, &mut all);
    assert_eq!(all, b"");
    assert_eq!(keys.timeout(now), None);
    // Also if it was slow after a read without input: the text comes just after that.
    keys.read(b"\x1d\x1b", now, &mut all);
    let empty_at = now + KEY_GAP / 10;
    assert!(!keys.handle_timeout(empty_at));
    keys.read(b"[200~text\r\x1b[201~", now + SECOND * 2, &mut all);
    assert_eq!(all, b"");
}

#[test]
fn the_help_comes_once_if_no_key_follows() {
    let (mut keys, now, mut guest) = (Keys::new(), Instant::now(), Vec::new());
    assert_eq!(keys.timeout(now), None);
    assert!(!keys.handle_timeout(now + SECOND));
    keys.read(b"a\x1d", now, &mut guest);
    assert_eq!(keys.timeout(now), Some(SECOND));
    let nearly = now + SECOND * 3 / 4;
    assert_eq!(keys.timeout(nearly), Some(SECOND / 4));
    assert!(!keys.handle_timeout(nearly));
    assert_eq!(keys.timeout(now + SECOND * 2), Some(Duration::ZERO));
    assert!(keys.handle_timeout(now + SECOND));
    assert!(!keys.handle_timeout(now + SECOND * 2));
    assert_eq!(keys.timeout(now + SECOND * 2), None);
    // It still waits for the key.
    let wishes = keys.read(b"q", now + SECOND * 60, &mut guest);
    assert!(wishes.leave);
    assert_eq!(guest, b"a");

    // Not after the key.
    let mut keys = Keys::new();
    keys.read(b"\x1d\x1d", now, &mut guest);
    assert_eq!(keys.timeout(now), None);
    keys.read(b"\x1d\x1b", now, &mut guest);
    assert!(!keys.handle_timeout(now + SECOND));
}

/// Texts with parts of the marks, which arrive in parts of any size, with pauses.
#[test]
fn nothing_of_a_pasted_text_reaches_the_guest() {
    const PARTS: &[&[u8]] = &[
        b"\x1b",
        b"[",
        b"2",
        b"0",
        b"1",
        b"\x1b[201",
        b"\x1b[200~",
        b"~",
        b"\x1dq",
        b"\x1d",
        b"q",
        b"command\r",
        b"\xe6\xbc",
        b"\xff",
    ];
    for seed in 0..5000 {
        let mut random = random_numbers(seed);
        let mut below = move |limit: usize| random() as usize % limit;
        let mut text = Vec::new();
        for _ in 0..below(20) {
            text.extend(PARTS[below(PARTS.len())]);
        }
        let has_end = |text: &[u8]| text.windows(PASTE_END.len()).any(|w| w == PASTE_END);
        if has_end(&text) {
            continue;
        }
        for is_complete in [true, false] {
            let mut input = b"a\x1d\x1b[200~".to_vec();
            input.extend(&text);
            if is_complete {
                input.extend(PASTE_END);
                input.extend(b"b\x1dq");
            }
            let (mut keys, mut now, mut guest) = (Keys::new(), Instant::now(), Vec::new());
            let (mut last, mut rest) = (Wishes::default(), &input[..]);
            while !rest.is_empty() {
                let part;
                (part, rest) = rest.split_at(1 + below(rest.len()));
                assert!(!last.leave);
                let new = keys.read(part, now, &mut guest);
                last = wishes(new.leave, last.help | new.help);
                // Longer pauses only where they are not between two keys.
                let pause = keys.timeout(now).unwrap_or_default();
                now += pause * below(100) as u32 / 100;
                assert!(!keys.handle_timeout(now));
            }
            if !is_complete {
                assert_eq!((&guest[..], last), (&b"a"[..], wishes(false, true)));
                now += PASTE_GAP;
                assert!(!keys.handle_timeout(now));
                last = keys.read(b"b\x1dq", now, &mut guest);
                last.help = true;
            }
            assert_eq!(guest, b"ab", "{input:x?}");
            assert_eq!(last, wishes(true, true));
        }
    }
}
