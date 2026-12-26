use std::panic::catch_unwind;

use super::*;

fn filter_with(charset: Charset, input: &[u8]) -> Vec<u8> {
    let mut output = Vec::new();
    Filter::new(charset).filter(input, &mut output);
    output
}

fn filter(input: &[u8]) -> Vec<u8> {
    filter_with(Charset::Utf8, input)
}

/// So that failures can be read.
fn shown(data: &[u8]) -> String {
    data.escape_ascii().to_string()
}

/// Panics if there is something in the output that the table of the specification does not have.
/// This does not use anything of the filter.
///
/// Also looks at the characters as the console of Linux does: there, each byte can be a control
/// character after SO, after some values of `CSI m`, and perhaps after restoring the cursor.
pub(in super::super) fn check(output: &[u8]) {
    let mut reads_bytes = false;
    let mut rest = std::str::from_utf8(output).expect("not UTF-8");
    while let Some(first) = rest.chars().next() {
        rest = &rest[first.len_utf8()..];
        if first != '\x1b' {
            let is_control = matches!(first, '\x07'..='\x0a' | '\r' | '\x0e' | '\x0f');
            let is_hidden = matches!(first, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
            match first {
                '\x0e' => reads_bytes = true,
                '\x0f' => reads_bytes = false,
                _ => assert!(
                    !reads_bytes || first.is_ascii(),
                    "{first:?} is read as bytes"
                ),
            }
            assert!(
                is_control || !(first.is_control() || is_hidden),
                "{first:?}"
            );
            continue;
        }
        let end = match rest.as_bytes()[0] {
            b'7' | b'8' | b'D' | b'E' | b'M' | b'=' | b'>' => 1,
            b'(' | b')' => {
                assert!(b"0AB".contains(&rest.as_bytes()[1]));
                2
            }
            b'[' => 1 + check_sequence(&rest[1..]),
            other => panic!("ESC {other:#x}"),
        };
        let sequence = &rest[..end];
        let font = |values: &str| values.split([';', ':']).any(|v| v == "11" || v == "12");
        let restores = ["8", "[u"].contains(&sequence)
            || (sequence.starts_with("[?") && sequence.ends_with('l') && sequence.contains("104"));
        if restores || sequence[1..].strip_suffix('m').is_some_and(font) {
            reads_bytes = true;
        }
        rest = &rest[end..];
    }
}

/// Returns the length.
fn check_sequence(text: &str) -> usize {
    let length = text.find(|c: char| c.is_ascii_alphabetic() || "@`".contains(c));
    let length = length.expect("a sequence without an end");
    let (values, last) = (&text[..length], text.as_bytes()[length]);
    let (is_private, values) = match values.strip_prefix('?') {
        Some(values) => (true, values),
        None => (false, values),
    };
    let numbers: Vec<Option<u32>> = match values {
        "" => vec![],
        _ => {
            let parts = values.split([';', ':']);
            parts
                .map(|v| (!v.is_empty()).then(|| v.parse().expect("a number")))
                .collect()
        }
    };
    let known = || numbers.iter().flatten().copied();
    assert!(numbers.len() <= 16 && known().all(|n| n <= 9999), "{text}");
    assert!(last == b'm' || !values.contains(':'), "{text}");
    let is_good = match (is_private, last) {
        (true, b'h' | b'l') => {
            let modes = [1, 7, 25, 47, 1047, 1048, 1049, 2004];
            !numbers.is_empty()
                && numbers
                    .iter()
                    .all(|n| n.is_some_and(|n| modes.contains(&n)))
        }
        (true, _) => false,
        (_, b'J') => known().all(|n| n <= 2),
        (_, b'S' | b'T') => numbers.len() <= 1,
        (_, b'b') => known().all(|n| n <= 999),
        (_, b'h' | b'l') => numbers == [Some(4)],
        (_, b's' | b'u') => numbers.is_empty(),
        _ => b"ABCDEFGH`adefKX@LMPIZrm".contains(&last),
    };
    assert!(is_good, "CSI {}", &text[..=length]);
    length + 1
}

/// What the filter makes of the input, after checking what is true for every input.
fn checked(input: &[u8]) -> Vec<u8> {
    let output = filter(input);
    check(&output);
    assert_eq!(shown(&filter(&output)), shown(&output), "not stable");
    let output = filter_with(Charset::Ascii, input);
    check(&output);
    assert!(output.is_ascii());
    filter(input)
}

/// In two parts at every place, and every byte alone.
fn check_parts(input: &[u8]) {
    let expected = checked(input);
    let parts = (0..=input.len()).map(|i| vec![&input[..i], &input[i..]]);
    for parts in parts.chain([input.chunks(1).collect()]) {
        let (mut filter, mut output) = (Filter::new(Charset::Utf8), Vec::new());
        for part in &parts {
            filter.filter(part, &mut output);
            // Also what the terminal has got until now has whole sequences only.
            check(&output);
        }
        assert_eq!(shown(&output), shown(&expected), "{}", shown(input));
    }
}

/// These are passed on as they are.
const ALLOWED: &[&str] = &[
    "plain ASCII ~",
    "é 漢字 𠮷 ─│┌ \u{301}\u{fffd}\u{a0}",
    "\x07\x08\t\n\r\x0e\x0f",
    "\x1b7\x1b8\x1bD\x1bE\x1bM\x1b=\x1b>",
    "\x1b(0\x1b(A\x1b(B\x1b)0\x1b)A\x1b)B",
    "\x1b[A\x1b[2B\x1b[3C\x1b[4D\x1b[5E\x1b[6F\x1b[7G\x1b[H\x1b[;5H\x1b[24;80H",
    "\x1b[5`\x1b[5a\x1b[5d\x1b[5e\x1b[1;2f\x1b[5I\x1b[5Z",
    "\x1b[J\x1b[0J\x1b[1J\x1b[2J\x1b[K\x1b[1K\x1b[2K\x1b[5X",
    "\x1b[5@\x1b[5L\x1b[5M\x1b[5P\x1b[S\x1b[5S\x1b[T\x1b[5T\x1b[b\x1b[999b",
    "\x1b[r\x1b[2;23r\x1b[4h\x1b[4l\x1b[s\x1b[u",
    "\x1b[m\x1b[0;1;38;5;208m\x1b[38:2::1:2:3m\x1b[4:3m\x1b[48;2;1;2;3m",
    "\x1b[?1h\x1b[?7l\x1b[?25l\x1b[?47h\x1b[?47l\x1b[?1047h\x1b[?1048h\x1b[?1049h",
    "\x1b[?1049l\x1b[?2004h\x1b[?7;25h",
    "\x1b[1;2;3;4;5;6;7;8;9;10;11;12;13;14;15;16m\x1b[9999C",
];

/// These become something else, mostly nothing.
const CHANGED: &[(&[u8], &str)] = &[
    // Questions, which a terminal would answer.
    (
        b"a\x1b[c\x1b[>c\x1b[=c\x1b[5n\x1b[6n\x1b[?6n\x1b[x\x1bZ\x05b",
        "ab",
    ),
    (
        b"a\x1b[?25$p\x1b[4$p\x1b[>q\x1b[?u\x1b[18t\x1b[21t\x1b[?1;1;1Sb",
        "ab",
    ),
    (
        b"a\x1bP$qm\x1b\\\x1bP+q544e\x1b\\\x1b]10;?\x07\x1b]4;1;?\x1b\\b",
        "ab",
    ),
    // The clipboard, titles, links and notifications.
    (
        b"a\x1b]52;c;aGk=\x07\x1b]0;title\x07\x1b]2;title\x1b\\b",
        "ab",
    ),
    (
        b"a\x1b]8;;http://example.com\x1b\\link\x1b]8;;\x1b\\b",
        "alinkb",
    ),
    (
        b"a\x1b]9;text\x07\x1b]777;notify;a;b\x07\x1b]1337;File=:AAAA\x07b",
        "ab",
    ),
    // Keys, images, and strings for other programs.
    (
        b"a\x1bP0;1|17/6c730d\x1b\\\x1bPq#0~\x1b\\\x1b_Gf=24;AAAA\x1b\\b",
        "ab",
    ),
    (b"a\x1b^text\x1b\\\x1bXtext\x1b\\b", "ab"),
    // Printing, windows, and reports of the mouse, the focus and the keys.
    (
        b"a\x1b[i\x1b[5i\x1b[?5i\x1b[8;25;80t\x1b[3;0;0t\x1b[22;0;0t\x1b[1tb",
        "ab",
    ),
    (
        b"a\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1b[?1004h\x1b[?9hb",
        "ab",
    ),
    (b"a\x1b[>4;2m\x1b[>1u\x1b[=1u\x1b[<u\x1b[?1mb", "ab"),
    // Resets, other sizes, tabs, and what is behind the screen.
    (
        b"a\x1bc\x1b[!p\x1b[?3h\x1b[3J\x1b[?2J\x1bH\x1b[g\x1b[3g\x1b#8b",
        "ab",
    ),
    (
        b"a\x1b[=2h\x1b[=3l\x1b[=3;1h\x1b[=h\x1b[=3 h\x1b[3h\x1b[20h\x1b[2h\x1b[4;20h\x1b[h\x1b[?h\x1b[?;h\x1b[?0h\x1b[?6hb",
        "ab",
    ),
    // Other sets of characters.
    (
        b"a\x1b%G\x1b%@\x1b(K\x1b(U\x1b)<\x1b*0\x1b+B\x1b-A\x1b F\x1bn\x1bo\x1b|\x1bN\x1bOb",
        "ab",
    ),
    (b"a\x1b((0\x1b(%5\x1b( Bb", "ab"),
    // Bytes between the values and the last one.
    (
        b"a\x1b[0 m\x1b[0%m\x1b[2 q\x1b[1$r\x1b[1 @\x1b[ A\x1b[!!Ab",
        "ab",
    ),
    // The title of a window in tmux and screen.
    (
        b"a\x1bktitle\x1b\\b\x1bkR\x07c\x1bkPx\x1b[1mtitle\nd",
        "abc\x1b[1mtitle\nd",
    ),
    // Whether the cursor blinks would stay so after the end.
    (b"a\x1b[?12h\x1b[?12l\x1b[?12;12hb", "ab"),
    (b"\x1b[?12;25h\x1b[?25;12l", "\x1b[?25h\x1b[?25l"),
    // Only the modes in the table stay.
    (b"\x1b[?1000;25;1006;1h", "\x1b[?25;1h"),
    // A character with the byte 0x9B, after which the console of Linux would read a sequence.
    (b"\x0e\xc3\x9b6n", "\x0e\x0f\u{db}\x0e6n"),
    (b"\x0e\x0f\xc3\x9b6n", "\x0e\x0f\u{db}6n"),
    (b"\x1b[11m\xc3\x9b6n\xc3\x9b", "\x1b[11m\x0f\u{db}6n\u{db}"),
    (b"\x1b[0;12;1m\xff", "\x1b[0;12;1m\x0f\u{fffd}"),
    (
        b"\x0e\x1b7\x0f\x1b8\xc3\x9b",
        "\x0e\x1b7\x0f\x1b8\x0f\u{db}\x0e",
    ),
    (b"\x1b[?1049;1000l", "\x1b[?1049l"),
    (b"\x1b[?;25h", "\x1b[?25h"),
    (b"a\x1b[?25:1hb", "ab"),
    // The numbers.
    (b"\x1b[007;000A", "\x1b[7;0A"),
    (b"a\x1b[10000Cb\x1b[99999999999999999999999999Cc", "abc"),
    (b"a\x1b[65537C\x1b[65536;1Cb", "ab"),
    (b"a\x1b[1000b\x1b[0;1000bb", "ab"),
    (b"a\x1b[0;3J\x1b[4Jb", "ab"),
    (
        b"a\x1b[1;1T\x1b[1;1;1;1;1T\x1b[;S\x1b[1s\x1b[;s\x1b[1ub",
        "ab",
    ),
    (b"a\x1b[1:2H\x1b[:Hb", "ab"),
    (b"a\x1b[1;2;3;4;5;6;7;8;9;10;11;12;13;14;15;16;17mb", "ab"),
    (b"a\x1b[1:2:3:4:5:6:7:8:9:10:11:12:13:14:15:16:mb", "ab"),
    // Something else in the middle.
    (b"a\x1b[1\nb", "a\nb"),
    (b"a\x1b[1\x1b[2Cb", "a\x1b[2Cb"),
    (b"a\x1b\x1b[2Cb", "a\x1b[2Cb"),
    (b"a\x1b\rb", "a\rb"),
    (b"a\x1b[1\x18Cb\x1b\x1a[c", "aCb[c"),
    (b"a\x1b]0;x\x18y\x1bPz\x1av", "ayv"),
    (b"a\x1b[1?2h\x1b[1<Ab", "a?2h<Ab"),
    (b"a\x1b[1 2Ab", "a2Ab"),
    (b"a\x1b[1\xc3\xa9b", "aéb"),
    (b"a\x1b\xc3\xa9b\x1b[\x7fc", "aébc"),
    // Strings end at the end of the line at the latest.
    (b"a\x1b]0;title\nb", "a\nb"),
    (b"a\x1b]0;t\r\x08\xff\xc3\xa9itle\x07b", "ab"),
    (b"a\x1b]0;x\x1b[31mb", "a\x1b[31mb"),
    // The console of Linux. These have no end.
    (b"a\x1b]Rb\x1b]P0aB1c2dc", "abc"),
    (b"a\x1b]P01\nb\x1b]P012\x1b[Ac\x1b]P1x", "a\nb\x1b[Acx"),
    (
        b"a\x1b]0R\x07b\x1b]0P\x07c\x1bPRx\x1b\\\x1bPPx\x1b\\d",
        "abcd",
    ),
    // Single control characters.
    (
        b"a\0\x01\x04\x05\x06\x0b\x0c\x10\x11\x13\x18\x1a\x1c\x1d\x1e\x1f\x7fb",
        "ab",
    ),
    // Not UTF-8: single bytes, too long forms, surrogates, and beyond the last character.
    (
        b"\x80a\xffb\xc0\xafc",
        "\u{fffd}a\u{fffd}b\u{fffd}\u{fffd}c",
    ),
    (b"\x9b31m\x9d0;x\x07", "\u{fffd}31m\u{fffd}0;x\x07"),
    (b"\xed\xa0\x80", "\u{fffd}\u{fffd}\u{fffd}"),
    (b"\xf4\x90\x80\x80", "\u{fffd}\u{fffd}\u{fffd}\u{fffd}"),
    (
        b"\xe6\xbc\x1b[Ax\xe6\xbcy\xe6\xe6\xbc\xa2",
        "\u{fffd}\x1b[Ax\u{fffd}y\u{fffd}漢",
    ),
    // Control characters in UTF-8.
    (
        b"a\xc2\x80\xc2\x85\xc2\x9b31m\xc2\x9d0;x\xc2\x9fb",
        "a31m0;xb",
    ),
    ("a\u{202a}\u{202e}\u{2066}\u{2069}b".as_bytes(), "ab"),
    (
        "\u{2029}\u{202f}\u{2065}\u{206a}".as_bytes(),
        "\u{2029}\u{202f}\u{2065}\u{206a}",
    ),
];

#[test]
fn what_is_needed_to_draw_is_passed_on() {
    for text in ALLOWED {
        let output = checked(text.as_bytes());
        assert_eq!(shown(&output), shown(text.as_bytes()));
    }
}

#[test]
fn everything_else_is_dropped() {
    for (input, expected) in CHANGED {
        let output = checked(input);
        assert_eq!(
            shown(&output),
            shown(expected.as_bytes()),
            "{}",
            shown(input)
        );
    }
}

/// The firmware starts with a new terminal, whatever ran before a reset. It would read the other
/// sequences for the arrow keys as Esc.
#[test]
fn the_start_of_the_firmware_ends_the_modes_of_the_guest_before() {
    let modes =
        "\x1b7\x1b[r\x1b8\x0f\x1b(B\x1b)B\x1b[0m\x1b[4l\x1b[?7h\x1b[?25h\x1b[?1l\x1b[?2004l\x1b>";
    let before = "\x1b[?1049h\x1b[2;5r\x1b[?1h\x1b=\x1b[?2004h\x1b[?25l\x1b[4h\x1b)0\x0e";
    let output = checked(format!("{before}a\x1b[=3hb").as_bytes());
    let expected = format!("{before}a\x1b[?1049l{modes}b");
    assert_eq!(shown(&output), shown(expected.as_bytes()));
    // Without the other screen, that is not left.
    let output = checked(b"\x1b[=3h");
    assert_eq!(shown(&output), shown(modes.as_bytes()));

    // The sequence can arrive in parts.
    check_parts(b"\x1b[?1049h\x1b[?1ha\x1b[=3hb");

    // What the filter knows of the terminal is as at the start, except for the saved cursor.
    let mut filter = Filter::new(Charset::Utf8);
    filter.filter(before.as_bytes(), &mut Vec::new());
    filter.filter(b"\x1b[=3h", &mut Vec::new());
    assert_eq!(shown(&filter.screen.repeat()), "\\x18\\x0f\\x1b(B\\x1b)B");

    // Who connects gets the last output of the guest at once, which can contain resets. Only what
    // the guest has changed after the last one counts.
    let mut filter = Filter::new(Charset::Utf8);
    let output = format!("{before}\x1b[=3h\x1b[?2004h{before}\x1b[=3h\x1b[?1h");
    filter.filter(output.as_bytes(), &mut Vec::new());
    let expected = "\\x18\\x0f\\x1b(B\\x1b)B\\x1b[?1h";
    assert_eq!(shown(&filter.screen.repeat()), expected);
}

/// Otherwise the terminal would get about ten times as much as the guest sends.
#[test]
fn a_start_after_another_one_is_only_dropped_if_there_was_nothing_in_between() {
    const START: &str = "\x1b[=3h";
    let once = filter(START.as_bytes());
    let check = |charset, between: &str, expected: &str| {
        let input = format!("{START}{between}{START}");
        let expected = match expected {
            "" => once.clone(),
            text => [&once, text.as_bytes(), &once].concat(),
        };
        let output = filter_with(charset, input.as_bytes());
        assert_eq!(shown(&output), shown(&expected), "{between:?}");
    };
    // What the terminal does not get changes nothing there.
    for between in [
        "",
        START,
        "\0",
        "\x18",
        "\x1b[6n",
        "\x1b]0;title\x07",
        "\u{9b}",
        "\x1b[?12h",
    ] {
        check(Charset::Utf8, between, "");
    }
    // Everything else can, also text: a line can be longer than the screen.
    for between in ALLOWED
        .iter()
        .chain(&["a", " ", "\n", "\r", "\x07", "\u{fc}"])
    {
        // The restart after this also ends the other screen.
        if !["47h", "1047h", "1049h"]
            .iter()
            .any(|mode| between.contains(mode))
        {
            check(Charset::Utf8, between, between);
        }
    }
    check(Charset::Ascii, "\u{fc}", "?");
    let output = filter(format!("{START}\x1b[?1049h{START}").as_bytes());
    let expected = [&once, &b"\x1b[?1049h\x1b[?1049l"[..], &once].concat();
    assert_eq!(shown(&output), shown(&expected));

    // A message of this program.
    let mut filter = Filter::new(Charset::Utf8);
    let mut output = Vec::new();
    filter.filter(START.as_bytes(), &mut output);
    filter.notice("a", &mut output);
    let length = output.len();
    filter.filter(START.as_bytes(), &mut output);
    assert_eq!(shown(&output[length..]), shown(&once));
}

/// Together with `OUTPUT_LIMIT`, this is what the specification says about the memory.
#[test]
fn the_output_is_at_most_a_few_times_as_long_as_the_input() {
    for (input, factor) in [
        (&b"\x1b[=3h"[..], 0.1),
        (b"\xff\x1b[=3h", 8.5),
        (b"a\x1b[=3h", 8.5),
        (b"\x1b[?47h\x1b[=3h", 8.5),
        (b"\x0e\xff\x1b[=3h", 8.5),
        (b"\x0e\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff", 5.0),
    ] {
        let input = input.repeat(1000);
        let ratio = checked(&input).len() as f64 / input.len() as f64;
        assert!(ratio <= factor, "{}: {ratio}", shown(&input[..12]));
    }
}

/// Every last byte, with each kind of values. So nothing is allowed by mistake.
#[test]
fn only_the_sequences_in_the_table_pass() {
    let mut allowed = 0;
    for last in 0x20..=0x7e_u8 {
        for prefix in ["", "?", ">", "=", "<"] {
            for values in [
                "",
                "1",
                "3",
                "4",
                "25",
                "1;2",
                "1;2;3;4;5",
                "1:2",
                ";",
                "1000",
            ] {
                let mut input = format!("\x1b[{prefix}{values}").into_bytes();
                input.push(last);
                // This is not passed on, but has an effect of its own.
                let is_firmware = (prefix, values, last) == ("=", "3", b'h');
                if !checked(&input).is_empty() && last >= 0x40 && !is_firmware {
                    allowed += 1;
                }
            }
        }
        for between in ["", "(", ")", "*", "#", " ", "%", "(("] {
            let mut input = format!("\x1b{between}").into_bytes();
            input.push(last);
            checked(&input);
        }
    }
    assert_eq!(allowed, count_allowed());
}

/// How many of them the check of the output allows.
fn count_allowed() -> usize {
    let mut count = 0;
    for last in 0x40..=0x7e_u8 {
        for values in [
            "",
            "1",
            "3",
            "4",
            "25",
            "1;2",
            "1;2;3;4;5",
            "1:2",
            ";",
            "1000",
        ] {
            let text = format!("{values}{}", char::from(last));
            count += usize::from(catch_unwind(|| check_sequence(&text)).is_ok());
        }
        // Here, some of the numbers may stay.
        if matches!(last, b'h' | b'l') {
            count += ["1", "25", "1;2", "1;2;3;4;5"].len();
        }
    }
    count
}

#[test]
fn a_string_without_an_end_hides_only_a_part() {
    for start in ["\x1b]", "\x1bP", "\x1b_", "\x1b^", "\x1bX", "\x1bk"] {
        let mut input = start.as_bytes().to_vec();
        input.extend([b'x'; MAX_STRING]);
        assert_eq!(filter(&input), b"");
        input.extend(b"yz");
        assert_eq!(checked(&input), b"yz");
    }
}

#[test]
fn the_parts_of_the_output_can_end_anywhere() {
    for text in ALLOWED {
        check_parts(text.as_bytes());
    }
    for (input, _) in CHANGED {
        check_parts(input);
    }
    let all: Vec<u8> = CHANGED
        .iter()
        .flat_map(|(input, _)| *input)
        .copied()
        .collect();
    check_parts(&all);
}

/// xorshift64.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % limit
    }

    fn of<'a>(&mut self, list: &[&'a [u8]]) -> &'a [u8] {
        list[self.below(list.len())]
    }
}

#[test]
fn random_output_only_becomes_what_is_in_the_table() {
    // Parts of sequences, so that most of the input is nearly valid.
    const PARTS: &[&[u8]] = &[
        b"\x1b",
        b"\x1b[",
        b"\x1b[?",
        b"\x1b]",
        b"\x1b]P",
        b"\x1bP",
        b"\x1bk",
        b"\x1b\\",
        b"\x1b(",
        b"?",
        b">",
        b";",
        b":",
        b"0",
        b"1",
        b"3",
        b"4",
        b"12",
        b"25",
        b"1049",
        b"9999",
        b"99999",
        b" ",
        b"$",
        b"h",
        b"l",
        b"m",
        b"J",
        b"T",
        b"b",
        b"s",
        b"u",
        b"A",
        b"n",
        b"c",
        b"t",
        b"B",
        b"R",
        b"\x07",
        b"\n",
        b"\x18",
        b"\xc2",
        b"\x9b",
        b"\xe2\x80",
        b"\xae",
        b"\xf0\x9f",
        b"\xff",
        b"\x7f",
    ];
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    for round in 0..20_000 {
        let mut input = Vec::new();
        for _ in 0..random.below(30) {
            match round % 2 {
                0 => input.push(random.below(256) as u8),
                _ => input.extend(random.of(PARTS)),
            }
        }
        let expected = checked(&input);
        let (mut filter, mut output, mut rest) =
            (Filter::new(Charset::Utf8), Vec::new(), &input[..]);
        while !rest.is_empty() {
            let part;
            (part, rest) = rest.split_at(1 + random.below(rest.len()));
            filter.filter(part, &mut output);
            check(&output);
        }
        assert_eq!(shown(&output), shown(&expected), "{}", shown(&input));
    }
}

/// The filter reads characters as the standard library does.
#[test]
fn wrong_characters_are_replaced_as_usual() {
    let mut random = Random(1);
    for _ in 0..20_000 {
        // Without control characters, and mostly with bytes that are only valid together.
        const FIRST: &[&[u8]] = &[
            b"a", b"\xc3", b"\xe0", b"\xe6", b"\xed", b"\xf0", b"\xf1", b"\xf4", b"\xf5", b"\xa9",
            b"\x90", b"\xa0", b"\xbf", b"\xc1",
        ];
        let input = (0..8).flat_map(|_| random.of(FIRST)).copied();
        // The filter waits for the rest of a character, so there is something after it.
        let input: Vec<u8> = input.chain(*b".").collect();
        assert_eq!(
            shown(&filter(&input)),
            shown(String::from_utf8_lossy(&input).as_bytes())
        );
    }
}

#[test]
fn a_terminal_without_unicode_gets_question_marks() {
    let input = "é漢𠮷 \u{85}\u{202e}\x1b[1mx".as_bytes();
    let output = filter_with(Charset::Ascii, input);
    assert_eq!(shown(&output), shown(b"??? \x1b[1mx"));
    assert_eq!(filter_with(Charset::Ascii, b"\xff\xe6\xbcx"), b"??x");
}

#[test]
fn the_environment_chooses_the_characters() {
    use Charset::{Ascii, Utf8};
    for (variables, expected) in [
        (&[][..], Ascii),
        (&[("LANG", "en_US.UTF-8")], Utf8),
        (&[("LANG", "C.utf8")], Utf8),
        (&[("LANG", "de_DE.UTF-8@euro")], Utf8),
        (&[("LANG", "C")], Ascii),
        (&[("LANG", "ja_JP.eucJP")], Ascii),
        (&[("LANG", "UTF-8")], Ascii),
        (&[("LANG", "en_US.UTF-8"), ("LC_ALL", "C")], Ascii),
        (&[("LANG", "en_US.UTF-8"), ("LC_ALL", "")], Utf8),
        (&[("LANG", "C"), ("LC_CTYPE", "C.UTF-8")], Utf8),
        (&[("LC_CTYPE", "C"), ("LC_ALL", "C.UTF-8")], Utf8),
    ] {
        let variable = |name: &str| {
            let found = variables.iter().find(|(n, _)| *n == name);
            found.map(|(_, value)| OsString::from(value))
        };
        assert_eq!(
            Charset::from_environment(variable),
            expected,
            "{variables:?}"
        );
    }
}

#[test]
fn a_message_is_shown_as_it_is_and_the_guest_continues() {
    for (charset, guest, expected) in [
        (
            Charset::Utf8,
            "",
            "\x1b7\x1b[r\x1b8\x0f\x1b(B\x1b[0m\x1b[4l\x1b[?7h\r\none é\r\ntwo[31m\r\n\x1b(B\x1b8",
        ),
        (
            Charset::Ascii,
            "\x1b[2;5r\x1b[4h\x1b[?7l\x1b(0\x0e",
            "\x1b7\x1b[r\x1b8\x0f\x1b(B\x1b[0m\x1b[4l\x1b[?7h\r\none ?\r\ntwo[31m\r\n\x1b[2;5r\
             \x1b(0\x1b8\x0e\x1b[4h\x1b[?7l",
        ),
    ] {
        let mut filter = Filter::new(charset);
        let mut output = Vec::new();
        filter.filter(guest.as_bytes(), &mut output);
        let length = output.len();
        filter.notice("one é\ntwo\x1b[31m\u{9b}\u{202e}\x7f\r\n", &mut output);
        assert_eq!(shown(&output[length..]), shown(expected.as_bytes()));
        filter.filter("\u{db}".as_bytes(), &mut output);
        check(&output);
    }
}
