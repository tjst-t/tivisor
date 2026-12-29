//! Requests of the guest as bytes: 07-variable-interface.md, 3.

use tivisor_common::variables::{MAX_REQUEST, Phase};

use super::requests::*;
use super::rules::empty;
use crate::guest::{Handled, WrongRequest, handle};
use crate::results::Refused;
use crate::rules::Variables;

/// Answers, and stores what has to be stored.
pub(super) fn answer(variables: &mut Variables, request: &[u8]) -> Vec<u8> {
    let answer = match handle(variables, request.to_vec()).expect("the VMM can send this") {
        Handled::Answer(answer) => answer,
        Handled::Store(content, pending) => {
            variables.replace(content);
            pending.answer(Ok(()))
        }
    };
    assert_eq!(answer.len(), request.len());
    answer
}

/// The result of a request for variables. The rest is only the same for errors without data.
pub(super) fn result(variables: &mut Variables, request: &[u8]) -> u64 {
    long(&answer(variables, request), 32)
}

/// Whether the answer is the request with only this result, at this place.
#[track_caller]
fn fails_with(request: &[u8], at: usize, number: u64) {
    let mut variables = Variables::new(empty());
    let before = variables.clone();
    let mut expected = request.to_vec();
    expected[at..at + 8].copy_from_slice(&error(number).to_le_bytes());
    let handled = handle(&mut variables, request.to_vec());
    assert_eq!(handled, Ok(Handled::Answer(expected)));
    assert_eq!(variables, before);
}

#[test]
fn a_variable_is_written_read_and_removed() {
    let mut variables = Variables::new(empty());
    let written = answer(&mut variables, &set("Name", 7, b"value"));
    let mut expected = set("Name", 7, b"value");
    expected[32..40].fill(0);
    assert_eq!(written, expected);

    // GUID, length, function, result; GUID, length, length of the name, attributes, name, value.
    let read = answer(&mut variables, &get("Name", 8));
    assert_eq!(long(&read, 32), 0);
    assert_eq!(long(&read, 40 + 16), 5);
    assert_eq!(long(&read, 40 + 24), 10);
    assert_eq!(read[72..76], 7_u32.to_le_bytes());
    assert_eq!(read[76..86], text("Name"));
    assert_eq!(read[86..], *b"value\xcc\xcc\xcc");

    // The attributes and the length are there without the value too.
    for room in [0, 4] {
        let read = answer(&mut variables, &get("Name", room));
        assert_eq!(long(&read, 32), error(5));
        assert_eq!(long(&read, 40 + 16), 5);
        assert_eq!(read[72..76], 7_u32.to_le_bytes());
        assert_eq!(read[86..], vec![0xcc; room]);
    }
    assert_eq!(long(&answer(&mut variables, &get("Name", 5)), 32), 0);
    fails_with(&get("Name", 5), 32, 14);

    assert_eq!(result(&mut variables, &set("Name", 7, b"")), 0);
    assert_eq!(result(&mut variables, &get("Name", 5)), error(14));
}

#[test]
fn all_names_can_be_listed() {
    let mut variables = Variables::new(empty());
    for name in ["b", "a", "long name"] {
        result(&mut variables, &set(name, 7, b"x"));
    }
    let (mut guid, mut name) = ([0; 16], text(""));
    let mut found = Vec::new();
    loop {
        let old = [&name[..], &[0xdd; 101]].concat();
        let answer = answer(&mut variables, &next(guid, old.len() as u64, &old));
        match long(&answer, 32) {
            0 => {}
            end => {
                assert_eq!(end, error(14));
                break;
            }
        }
        guid.copy_from_slice(&answer[40..56]);
        let len = long(&answer, 56) as usize;
        name = answer[64..64 + len].to_vec();
        // The rest of the room stays as it was.
        let rest = &answer[64 + len..];
        assert!(rest.iter().rev().take(50).all(|b| *b == 0xdd));
        if guid == VENDOR {
            found.push(name.clone());
        }
    }
    assert_eq!(found, ["a", "b", "long name"].map(text));

    // Too little room tells how much is needed.
    let after = |room: usize| {
        let mut name = text("b");
        name.resize(room, 0xdd);
        next(VENDOR, room as u64, &name)
    };
    for room in [4, 5, 19] {
        let answer = answer(&mut variables, &after(room));
        assert_eq!((long(&answer, 32), long(&answer, 56)), (error(5), 20));
        assert_eq!(answer[64..], after(room)[64..]);
    }
    let last = answer(&mut variables, &after(20));
    assert_eq!((long(&last, 32), &last[64..]), (0, &text("long name")[..]));
}

/// The table for the variables in 3.4, from the top.
#[test]
fn wrong_requests_get_an_error() {
    // Shorter than the fixed items.
    for (function, len) in [(1, 36), (3, 36), (2, 24), (8, 24), (4, 28), (11, 8)] {
        for short in [0, len - 1] {
            fails_with(&request(function, &vec![0; short]), 32, 4);
        }
        let mut variables = Variables::new(empty());
        assert_ne!(
            result(&mut variables, &request(function, &vec![0; len])),
            error(4)
        );
    }

    // Lengths that do not fit.
    let name = text("ab");
    let rest = [&name[..], b"1234"].concat();
    for (value_len, name_len) in [
        (5, 6),
        (4, 7),
        (0, 11),
        (u64::MAX, 6),
        (4, u64::MAX),
        (u64::MAX - 5, 6),
        (1 << 63, 1 << 63),
        (6, u64::MAX - 5),
    ] {
        for function in [1, 3] {
            fails_with(
                &request(function, &access(value_len, name_len, 7, &rest)),
                32,
                4,
            );
        }
    }
    for len in [7, 1 << 32, u64::MAX, u64::MAX - 23] {
        fails_with(&next(VENDOR, len, &name), 32, 4);
        fails_with(&lock(len, &name), 32, 4);
    }

    // Names.
    let bad: [&[u8]; 7] = [
        b"",
        b"a",
        b"a\0\0",
        b"a\0b\0",
        b"\0\0",
        b"a\0\0\0b\0\0\0",
        b"\0\0a\0\0\0",
    ];
    for name in bad {
        let len = name.len() as u64;
        let rest = [name, b"1234"].concat();
        for function in [1, 3] {
            fails_with(&request(function, &access(4, len, 7, &rest)), 32, 2);
        }
        fails_with(&lock(len, name), 32, 2);
    }
    for name in [&b""[..], b"\0", b"a\0", b"a\0b\0", b"a\0b"] {
        fails_with(&next(VENDOR, name.len() as u64, name), 32, 2);
    }
    // There is no such variable.
    fails_with(&next(VENDOR, 4, b"a\0\0\0"), 32, 2);

    // Functions that do not exist here, whatever follows.
    for function in [0, 7, 9, 10, 12, 13, 14, 1 << 32 | 1, u64::MAX] {
        fails_with(&request(function, &[0; 64]), 32, 3);
        fails_with(&request(function, &[]), 32, 3);
    }
}

#[test]
fn wrong_policies_get_an_error() {
    const AT: usize = 24 + 12;
    for (signature, version) in [(b"VCPC", 0), (b"VCPC", 2), (b"CPCV", 1), (b"\0\0\0\0", 1)] {
        for command in 0..8 {
            fails_with(
                &policy(signature, version, command, &entry().bytes()),
                AT,
                2,
            );
        }
    }
    for command in [0, 1, 4, 6, 7, 8, u32::MAX] {
        fails_with(&policy(b"VCPC", 1, command, &entry().bytes()), AT, 3);
    }
    fails_with(&policy(b"VCPC", 1, 2, &[]), AT, 4);
    // Shorter than the fixed part, or than its own size.
    let whole = entry().bytes();
    for len in [0, 43, 44, whole.len() - 1] {
        fails_with(&policy(b"VCPC", 1, 3, &whole[..len]), AT, 4);
    }
    let state = |name: &[u8]| [&VENDOR[..], &[1, 0x55], name].concat();
    type Change = fn(&mut Entry);
    let wrong: Vec<(&str, Change)> = vec![
        ("version", |e| e.version = 0x10001),
        ("no size", |e| e.size = Some(0)),
        ("small size", |e| e.size = Some(43)),
        ("name in the fixed part", |e| e.name_at = Some(43)),
        ("name after the end", |e| e.name_at = Some(55)),
        ("name far after the end", |e| e.name_at = Some(u16::MAX)),
        ("odd name", |e| e.name = b"a\0\0".into()),
        ("name without end", |e| e.name = b"a\0b\0".into()),
        ("zero in the name", |e| e.name = b"a\0\0\0b\0\0\0".into()),
        ("lock", |e| e.lock = 4),
        ("other lock", |e| e.lock = 0xff),
        ("no state", |e| e.lock = 3),
        ("lengths", |e| (e.min, e.max) = (2, 1)),
        ("attributes", |e| (e.required, e.forbidden) = (3, 6)),
    ];
    for (what, change) in wrong {
        println!("{what}");
        let mut entry = entry();
        change(&mut entry);
        fails_with(&entry.add(), AT, 2);
    }
    for name in [&b""[..], b"\0", b"\0\0", b"a\0", b"a\0\0\0b\0\0\0"] {
        let entry = Entry {
            lock: 3,
            state: state(name),
            ..entry()
        };
        fails_with(&entry.add(), AT, 2);
    }
    // Only one of the two bytes before the name.
    let entry = Entry {
        lock: 3,
        state: [&VENDOR[..], &[1]].concat(),
        ..entry()
    };
    fails_with(&entry.add(), AT, 2);
}

#[test]
fn policies_are_registered_until_the_end_of_dxe() {
    const AT: usize = 24 + 12;
    let mut variables = Variables::new(empty());
    // Whether they have an effect.
    let mut expected = policy(b"VCPC", 1, 2, &[1]);
    expected[AT..AT + 8].fill(0);
    let found = answer(&mut variables, &policy(b"VCPC", 1, 2, &[0]));
    assert_eq!(found, expected);

    let state = [&VENDOR[..], &[9, 0x55], &text("State")].concat();
    let by_state = Entry {
        lock: 3,
        state,
        name: text("ByState"),
        ..entry()
    };
    let always = Entry {
        lock: 1,
        name: text("Always"),
        ..entry()
    };
    let everything = Entry {
        max: 3,
        name: Vec::new(),
        ..entry()
    };
    for entry in [by_state, always, everything] {
        // What follows the entry does not matter.
        let request = policy(b"VCPC", 1, 3, &[&entry.bytes()[..], &[0xff; 100]].concat());
        assert_eq!(long(&answer(&mut variables, &request), AT), 0);
        assert_eq!(long(&answer(&mut variables, &request), AT), error(20));
    }
    let name = text("Locked");
    assert_eq!(result(&mut variables, &lock(name.len() as u64, &name)), 0);
    // All of that counts later.
    for name in ["ByState", "Always", "Locked", "Other"] {
        assert_eq!(result(&mut variables, &set(name, 7, b"1234")), 0);
    }
    variables.set_phase(Phase::EndOfDxe);
    let write = |variables: &mut Variables, name, value| result(variables, &set(name, 7, value));
    assert_eq!(write(&mut variables, "ByState", b"123"), 0);
    assert_eq!(write(&mut variables, "State", &[9]), 0);
    assert_eq!(write(&mut variables, "ByState", b"456"), error(8));
    assert_eq!(write(&mut variables, "Always", b"123"), error(8));
    assert_eq!(write(&mut variables, "Locked", b"123"), error(8));
    assert_eq!(write(&mut variables, "Other", b"1234"), error(2));
    assert_eq!(long(&answer(&mut variables, &entry().add()), AT), error(8));
    let name = text("Later");
    assert_eq!(
        result(&mut variables, &lock(name.len() as u64, &name)),
        error(15)
    );

    // The firmware can close them itself. Then its own variables are still free.
    let mut variables = Variables::new(empty());
    let close = policy(b"VCPC", 1, 5, &[]);
    assert_eq!(long(&answer(&mut variables, &close), AT), 0);
    assert_eq!(long(&answer(&mut variables, &close), AT), 0);
    assert_eq!(long(&answer(&mut variables, &entry().add()), AT), error(8));
}

#[test]
fn the_guest_can_ask_for_the_limits() {
    let mut variables = Variables::new(empty());
    let most = answer(&mut variables, &request(11, &[0; 8]));
    assert_eq!((long(&most, 32), long(&most, 40)), (0, 65_496));
    let ask = |attributes: u32| {
        // The firmware sends four more bytes.
        request(
            4,
            &[&[0; 24][..], &attributes.to_le_bytes(), &[0; 4]].concat(),
        )
    };
    let room = answer(&mut variables, &ask(7));
    let numbers = [32, 40, 48, 56].map(|at| long(&room, at));
    assert_eq!(numbers, [0, 384 << 10, 384 << 10, 65_460]);
    let room = answer(&mut variables, &ask(6));
    let numbers = [32, 40, 48, 56].map(|at| long(&room, at));
    assert_eq!(numbers, [0, 256 << 10, 256 << 10, 65_460]);
    for (attributes, number) in [(0, 2), (1, 2), (5, 2), (0x100, 2), (0x17, 3)] {
        fails_with(&ask(attributes), 32, number);
    }
    variables.set_phase(Phase::Runtime);
    assert_eq!(result(&mut variables, &ask(3)), error(2));
    let room = answer(&mut variables, &ask(7));
    assert_eq!([32, 40].map(|at| long(&room, at)), [0, 320 << 10]);
}

/// The longest request has room for the longest variable.
#[test]
fn the_longest_variable_can_be_written_and_read() {
    let mut variables = Variables::new(empty());
    let longest = 65_460 - text("Name").len();
    let write = set("Name", 7, &vec![1; longest]);
    assert_eq!(write.len(), MAX_REQUEST);
    assert_eq!(result(&mut variables, &write), 0);
    let read = answer(&mut variables, &get("Name", longest));
    assert_eq!(read.len(), MAX_REQUEST);
    assert_eq!(long(&read, 32), 0);
    // `APPEND`.
    let more = result(&mut variables, &set("Name", 7 | 0x40, &[1]));
    assert_eq!(more, error(9));
}

/// The device of the VMM never sends these.
#[test]
fn only_the_vmm_can_be_wrong_in_these_ways() {
    let wrong = [
        Vec::new(),
        vec![0; 23],
        outer([0; 16], &[0; 16]),
        outer(VARIABLES, &[0; 15]),
        outer(POLICIES, &[0; 19]),
        request(5, &[]),
        request(6, &[]),
        [&request(1, &[0; 36])[..], &[0]].concat(),
        request(1, &[0; 36])[..75].into(),
    ];
    for request in wrong {
        let mut variables = Variables::new(empty());
        assert_eq!(handle(&mut variables, request), Err(WrongRequest));
        assert_eq!(variables, Variables::new(empty()));
    }
}

/// 07-variable-interface.md (3.5) has the same table as the product.
#[test]
fn all_results_are_in_the_document() {
    let document = include_str!("../../../../docs/spec/03-firmware-boot/07-variable-interface.md");
    let start = document.find("### 3.5").expect("the chapter exists");
    let rest = &document[start..];
    let table = &rest[..rest[4..].find("\n### ").unwrap()];
    let mut found: Vec<(String, u64)> = Vec::new();
    for line in table.lines().filter(|line| line.starts_with("| `")) {
        let cells: Vec<_> = line.split('|').map(str::trim).collect();
        found.push((cells[1].trim_matches('`').into(), cells[2].parse().unwrap()));
    }
    found.sort();
    let mut expected = Vec::new();
    for (name, refused, number) in Refused::ALL {
        assert_eq!(refused.code(), error(*number));
        expected.push((name.to_string(), *number));
    }
    expected.sort();
    assert_eq!(found, expected);
}

/// Nothing that a guest sends makes this process panic or exceed a limit, or has an effect together
/// with an error.
#[test]
fn hostile_guests_get_answers() {
    send_random_requests(0x339, 30_000);
}

#[test]
#[ignore = "takes minutes"]
fn hostile_guests_get_answers_long() {
    for seed in 0..10 {
        send_random_requests(seed, 200_000);
    }
}

fn send_random_requests(seed: u64, count: usize) {
    let mut random = Random(seed);
    let (mut good, mut bad) = (0, 0);
    let mut variables = Variables::new(empty());
    for i in 0..count {
        if i % 97 == 0 {
            // Whatever a guest does, the VM can be saved, and the saved data are accepted.
            let loaded = super::state::saved(&variables);
            let loaded = crate::state::load(&loaded).unwrap();
            assert_eq!(loaded.variables, variables);
            variables.reset();
            variables.set_phase(random.one(&Phase::ALL));
        }
        let request = random_request(&mut random);
        let before = variables.clone();
        let answer = answer(&mut variables, &request);
        assert_eq!(answer[..32], request[..32]);
        let at = if request[..16] == VARIABLES { 32 } else { 36 };
        match long(&answer, at) {
            0 => good += 1,
            code => {
                bad += 1;
                assert!(
                    Refused::ALL
                        .iter()
                        .any(|(_, refused, _)| refused.code() == code)
                );
                assert_eq!(variables, before);
            }
        }
    }
    println!("{good} without an error, {bad} with one");
    assert!(good > count / 10 && bad > count / 10);
}
