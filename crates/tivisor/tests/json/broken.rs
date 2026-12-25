//! Correct messages that were broken a little.
//!
//! To repeat a failure, set the number that it shows:
//!
//! ```text
//! TIVISOR_JSON_SEED=<number> cargo test --test json broken_messages -- --nocapture
//! ```

use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufWriter, Write as _};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use crate::json::{Limits, MESSAGE_SIZE, read_message};
use crate::measure_memory;
use crate::tree::{describe, hex, write_again};

type Random = dyn FnMut() -> u64;

/// The same numbers for the same seed.
fn random_numbers(seed: u64) -> impl FnMut() -> u64 {
    let mut state = 0x9e37_79b9_7f4a_7c15 ^ seed.wrapping_mul(0xd134_2543_de82_ef95);
    move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 16
    }
}

fn below(random: &mut Random, limit: usize) -> usize {
    (random() % limit as u64) as usize
}

fn one_of<T: Copy>(random: &mut Random, choices: &[T]) -> T {
    choices[below(random, choices.len())]
}

/// Messages of the API.
const MESSAGES: [&str; 6] = [
    r#"{"method":"io.github.tjst-t.tivisor.vm0.GetStatus"}"#,
    r#"{"method":"io.github.tjst-t.tivisor.vm0.Pause","parameters":{"timeout_ms":30000,"request_id":"a-1","instance":null}}"#,
    r#"{"method":"io.github.tjst-t.tivisor.vm0.Subscribe","parameters":{"after":17},"more":true,"oneway":false}"#,
    r#"{ "method" : "x.Resume" , "parameters" : { "reasons" : [ "operator" , "disk_error" ] } }"#,
    r#"{"parameters":{"events":[{"sequence":1,"time_ms":1766660000000,"boot":0,"kind":"disk_error","message":"\u001b[1m\ud83d\ude00\n\"é…"},{"sequence":2,"pause_reasons":[]}],"missed":false,"next":2},"continues":true}"#,
    r#"{"error":"io.github.tjst-t.tivisor.vm0.Busy","parameters":{"summary":{"state":"paused","boot":-0,"sequence":9007199254740991},"retry":"after_change","blockers":[{"operations":["save"]}]}}"#,
];

/// What is likely to matter when it is inserted.
const PIECES: [&[u8]; 40] = [
    b",",
    b":",
    b"\"",
    b"{",
    b"}",
    b"[",
    b"]",
    b"\\",
    b" ",
    b"\n",
    b"\0",
    b"-",
    b"0",
    b"1",
    b".0",
    b"e1",
    b"null",
    b"true",
    b"NaN",
    b"Infinity",
    b"9007199254740991",
    b"9007199254740992",
    b"-9007199254740992",
    b"18446744073709551616",
    b"\"a\":1,",
    b"\"\":[],",
    b"{}",
    b"[[[[[[[",
    b"\\u0000",
    b"\\u0061",
    b"\\ud83d",
    b"\\ude00",
    b"\\uD83D\\uDE00",
    b"\\n",
    b"\\x",
    b"\xff",
    b"\xef\xbb\xbf",
    b"\xc3\xa9",
    b"\xed\xa0\x80",
    b"\xf0\x9f\x98\x80",
];

fn random_message(random: &mut Random) -> Vec<u8> {
    if below(random, 3) == 0 {
        return one_of(random, &MESSAGES).as_bytes().to_vec();
    }
    let mut text = String::new();
    random_space(random, &mut text);
    random_object(random, 7, &mut text);
    random_space(random, &mut text);
    if below(random, 200) == 0 {
        // Around the largest size.
        let size = MESSAGE_SIZE - 5 + below(random, 10);
        text.extend(std::iter::repeat_n(' ', size.saturating_sub(text.len())));
    }
    text.into_bytes()
}

fn random_space(random: &mut Random, text: &mut String) {
    if below(random, 8) == 0 {
        text.push(one_of(random, &[' ', '\t', '\n', '\r']));
    }
}

fn random_object(random: &mut Random, levels_left: usize, text: &mut String) {
    text.push('{');
    let count = below(random, 5);
    for i in 0..count {
        random_space(random, text);
        text.push('"');
        // Sometimes another member has the same name.
        write!(text, "{}", if below(random, 30) == 0 { 0 } else { i }).unwrap();
        random_characters(random, 2, text);
        text.push('"');
        random_space(random, text);
        text.push(':');
        random_value(random, levels_left, text);
        text.push_str(if i + 1 < count { "," } else { "" });
    }
    text.push('}');
}

fn random_value(random: &mut Random, levels_left: usize, text: &mut String) {
    random_space(random, text);
    match below(random, if levels_left > 0 { 9 } else { 6 }) {
        0 => text.push_str("null"),
        1 => text.push_str(one_of(random, &["true", "false"])),
        2 => write!(text, "{}", below(random, 1000)).unwrap(),
        3 => {
            let number = random() as i64 >> below(random, 48);
            let sign = if below(random, 2) == 0 { "-" } else { "" };
            write!(text, "{sign}{number}").unwrap();
        }
        4 | 5 => {
            text.push('"');
            // Around the largest length of a string.
            let count = if below(random, 50) == 0 { 600 } else { 10 };
            random_characters(random, count, text);
            text.push('"');
        }
        6 | 7 => random_object(random, levels_left - 1, text),
        _ => {
            text.push('[');
            // Together with others, around the largest number of elements.
            let count = if below(random, 50) == 0 { 2500 } else { 5 };
            let count = below(random, count);
            for i in 0..count {
                // One in 100 has something in it. More would be too large.
                let levels = if count < 5 || below(random, 100) == 0 {
                    levels_left - 1
                } else {
                    0
                };
                random_value(random, levels, text);
                text.push_str(if i + 1 < count { "," } else { "" });
            }
            text.push(']');
        }
    }
    random_space(random, text);
}

fn random_characters(random: &mut Random, max: usize, text: &mut String) {
    for _ in 0..below(random, max + 1) {
        match below(random, 6) {
            0 => text.push_str(one_of(
                random,
                &["\\\"", "\\\\", "\\/", "\\b", "\\f", "\\n", "\\r", "\\t"],
            )),
            1 => write!(text, "\\u{:04x}", 1 + below(random, 0xd7ff)).unwrap(),
            2 => write!(text, "\\ud83D\\uDe{:02X}", below(random, 256)).unwrap(),
            3 => text.push(one_of(
                random,
                &['é', '€', '😀', '\u{7f}', '\u{9b}', '\u{ffff}'],
            )),
            _ => text.push(char::from(b'a' + below(random, 26) as u8)),
        }
    }
}

/// A message in which up to 3 things were changed.
fn broken_message(seed: u64) -> Vec<u8> {
    let mut random = random_numbers(seed);
    let random: &mut Random = &mut random;
    // The first numbers for similar seeds are similar.
    (0..8).for_each(|_| _ = random());
    let mut message = random_message(random);
    for _ in 0..below(random, 4) {
        let start = below(random, message.len() + 1);
        let end = (start + 1 + below(random, 8)).min(message.len());
        match below(random, 6) {
            0 if start < message.len() => message[start] ^= 1 << below(random, 8),
            1 => _ = message.drain(start..end),
            2 => _ = message.splice(start..start, one_of(random, &PIECES).iter().copied()),
            3 => _ = message.splice(start..end, one_of(random, &PIECES).iter().copied()),
            4 => {
                let other = random_message(random);
                message.truncate(start);
                message.extend_from_slice(&other[below(random, other.len() + 1)..]);
            }
            _ if below(random, 4) == 0 => message.truncate(start),
            _ => {}
        }
    }
    message
}

/// Checks one message. Returns whether a server and a client would accept it.
fn check(message: &[u8]) -> [bool; 2] {
    [(Limits::REQUEST, 256 << 10), (Limits::RESPONSE, 3 << 20)].map(|(limits, max_memory)| {
        let (result, memory) = measure_memory(|| read_message(message, limits));
        // The smallest vector on each level, and 72 bytes for the 2 bytes of an element: a value
        // has 24 bytes, and the vector is copied to one that is twice as large.
        let expected = max_memory.min(4096 + 40 * message.len());
        assert!(memory <= expected, "{memory} bytes, not {expected}");
        let Ok(object) = result else {
            return false;
        };
        // Longer escapes can make it too long. Those of the tests are never that long.
        let mut again = write_again(object.members()).unwrap();
        assert!(again.len() <= MESSAGE_SIZE);
        assert_eq!(again.pop(), Some(0));
        assert_eq!(read_message(&again, limits).as_ref(), Ok(&object));
        true
    })
}

fn check_broken_messages(count: u64) {
    let first = std::env::var("TIVISOR_JSON_SEED").map(|seed| seed.parse().unwrap());
    let seeds = first.map_or(0..count, |seed: u64| seed..seed + 1);
    let is_one = seeds.end - seeds.start == 1;
    let mut accepted = [0; 2];
    for seed in seeds {
        let message = broken_message(seed);
        match catch_unwind(AssertUnwindSafe(|| check(&message))) {
            Ok(result) => (0..2).for_each(|i| accepted[i] += u64::from(result[i])),
            Err(panic) => {
                println!("TIVISOR_JSON_SEED={seed}: {}", message.escape_ascii());
                resume_unwind(panic);
            }
        }
    }
    println!("accepted by a server and a client: {accepted:?}");
    // Otherwise, the messages would not test much.
    let expected = count / 4..count * 3 / 4;
    assert!(
        is_one || accepted.iter().all(|n| expected.contains(n)),
        "{accepted:?}"
    );
}

#[test]
fn broken_messages() {
    check_broken_messages(10_000);
}

#[test]
#[ignore = "only for the long tests"]
fn many_broken_messages() {
    check_broken_messages(1_000_000);
}

/// For `scripts/compare-json.py`, which says where the file shall be. Each line has the limits,
/// the seed, the message, and the reason for refusing it or the two results.
#[test]
#[ignore = "scripts/compare-json.py runs this"]
fn write_comparison() {
    let Some(path) = std::env::var_os("TIVISOR_JSON_COMPARISON") else {
        println!("NOTHING TO DO, because TIVISOR_JSON_COMPARISON is not set");
        return;
    };
    let count: u64 = std::env::var("TIVISOR_JSON_COUNT")
        .unwrap()
        .parse()
        .unwrap();
    let mut file = BufWriter::new(File::create(path).unwrap());
    for seed in 0..count {
        let message = broken_message(seed);
        for (name, limits) in [("request", Limits::REQUEST), ("response", Limits::RESPONSE)] {
            let result = match read_message(&message, limits) {
                Ok(object) => {
                    let mut again = write_again(object.members()).unwrap();
                    again.pop();
                    format!("ok {} {}", describe(object.members()), hex(&again))
                }
                Err(error) => format!("refused {error:?}"),
            };
            writeln!(file, "{name} {seed} x{} {result}", hex(&message)).unwrap();
        }
    }
    file.flush().unwrap();
}
