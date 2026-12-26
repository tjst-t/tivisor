use super::super::filter::{Charset, Filter};
use super::*;

/// The state after filtered output that was written completely.
fn after(output: &str) -> Screen {
    let mut screen = Screen::default();
    assert_eq!(screen.follow(output.as_bytes(), output.len()), output.len());
    screen
}

#[test]
fn every_change_is_followed_repeated_and_reset() {
    for (output, repeat) in [
        ("", "\x1b(B\x1b)B"),
        ("\x1b[?1049h", "\x1b[?1049h\x1b(B\x1b)B"),
        ("\x1b[?25;47h", "\x1b[?47h\x1b(B\x1b)B"),
        ("\x1b[2;23r", "\x1b7\x1b[2;23r\x1b8\x0f\x1b(B\x1b)B"),
        ("\x1b[5r", "\x1b7\x1b[5;0r\x1b8\x0f\x1b(B\x1b)B"),
        ("\x1b(0\x1b)A\x0e", "\x1b(0\x1b)A\x0e"),
        ("\x1b[4h", "\x1b(B\x1b)B\x1b[4h"),
        ("\x1b[?7l", "\x1b(B\x1b)B\x1b[?7l"),
        ("\x1b[?25l", "\x1b(B\x1b)B\x1b[?25l"),
        ("\x1b[?1h", "\x1b(B\x1b)B\x1b[?1h"),
        ("\x1b=", "\x1b(B\x1b)B\x1b="),
        ("\x1b[?2004h", "\x1b(B\x1b)B\x1b[?2004h"),
        // Restoring the cursor.
        ("\x0e\x1b7\x0f\x1b8", "\x1b(B\x1b)B\x0e"),
        ("\x0e\x1b[s\x0f\x1b[u", "\x1b(B\x1b)B\x0e"),
        ("\x0e\x1b[?1048h\x0f\x1b[?1048l", "\x1b(B\x1b)B\x0e"),
        // Text and colors are not a part of the state.
        ("\x1b[2;23Hé漢𠮷x\x1b[1;7m\x1b[2J\x1b[4`", "\x1b(B\x1b)B"),
    ] {
        let screen = after(output);
        let text = |data: Vec<u8>| data.escape_ascii().to_string();
        let start = "\x18\x0f";
        assert_eq!(
            text(screen.repeat()),
            text(format!("{start}{repeat}").into()),
            "{output:?}"
        );
        // The start of the reset is for the terminal only.
        let reset = String::from_utf8(screen.reset()).unwrap();
        let reset = reset.strip_prefix('\x18').unwrap();
        assert_eq!(
            after(&format!("{output}{reset}")).repeat(),
            after("").repeat()
        );
        assert_eq!(reset.contains("\x1b[?1049l"), output.contains("1049"));
        // Both are filtered output too.
        for part in [reset.as_bytes(), repeat.as_bytes()] {
            let mut filtered = Vec::new();
            Filter::new(Charset::Utf8).filter(part, &mut filtered);
            assert_eq!(text(filtered), text(part.to_vec()));
        }
    }
}

/// Every part of it, because some of them are not a part of the state.
#[test]
fn the_reset_ends_everything_that_a_guest_can_change() {
    let end = "\x1b7\x1b[r\x1b8\x0f\x1b(B\x1b)B\x1b[0m\x1b[4l\x1b[?7h\x1b[?25h\x1b[?1l\x1b[?2004l\x1b>\r\n";
    for (output, leaves) in [
        ("", ""),
        ("\x1b[?1049h", "\x1b[?1049l"),
        ("\x1b[?47h", "\x1b[?47l"),
        ("\x1b[?1047h", "\x1b[?1047l"),
        ("\x1b[?1049h\x1b[?1049l", ""),
        (
            "\x1b[1;31m\x1b[2;5r\x0e\x1b[4h\x1b[?7l\x1b[?25l\x1b[?1h\x1b=",
            "",
        ),
    ] {
        let reset = after(output).reset().escape_ascii().to_string();
        let expected = format!("\x18{leaves}{end}");
        assert_eq!(reset, expected.as_bytes().escape_ascii().to_string());
    }
}

#[test]
fn only_whole_characters_and_sequences_count() {
    let units = [
        "a",
        "\x1b[?1049h",
        "é",
        "\x1b(0",
        "漢",
        "\x1b7",
        "𠮷",
        "\x1b[1;31m",
        "\x1b[4`",
        "\n",
    ];
    let output = units.concat();
    for written in 0..=output.len() {
        let mut expected = 0;
        for unit in units {
            if expected + unit.len() > written {
                break;
            }
            expected += unit.len();
        }
        let mut screen = Screen::default();
        assert_eq!(screen.follow(output.as_bytes(), written), expected);
        assert_eq!(screen.alternate.is_some(), written >= 9);
    }
}
