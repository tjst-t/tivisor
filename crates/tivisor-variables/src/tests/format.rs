//! The bytes of a file.

use tivisor_common::codec::Error;
use tivisor_common::sha256::sha256;

use super::*;

const TIME: Time = Time {
    year: 2026,
    month: 12,
    day: 28,
    hour: 23,
    minute: 59,
    second: 58,
};

fn known() -> (About, Content) {
    let about = About {
        reason: Reason::Changed,
        note: "né".into(),
        source: Some(Generation {
            store: StoreId::from_bytes([0x66; 16]),
            number: number(3, 4),
            hash: vec![9],
        }),
    };
    let mut content = content(0x0403_0201);
    content.settings.limits.runtime_count = 5;
    let mut signed = content.variables[0].clone();
    signed.name = vec![0x41, 0xd800];
    signed.attributes = 0x27;
    signed.value = vec![0xee];
    signed.time = Some(TIME);
    signed.signer = Some([0x99; 32]);
    content.variables.insert(0, signed);
    (about, content)
}

/// A change here is a change of the format, which needs another version.
#[test]
fn the_bytes_are_known() {
    let (about, content) = known();
    let mut expected = [
        &b"TVUEFIV\0"[..],
        &[1, 0, 0, 0],
        &[0x77; 16],
        &[2, 0, 0, 0, 0, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0],
        // The reason, the text and the source.
        &[5, 3, 0, 0, 0, b'n', 0xc3, 0xa9, 1],
        &[0x66; 16],
        &[
            3, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 9,
        ],
        // The settings.
        &[
            1, 0, 0, 2, 0, 0, 0, 6, 0, 0, 4, 0, 0, 0, 0, 5, 0, 5, 0, 0, 0,
        ],
        // Two variables.
        &[2, 0, 0, 0],
        &[0x11; 16],
        &[
            2, 0, 0, 0, 0x41, 0, 0, 0xd8, 0x27, 0, 0, 0, 1, 0, 0, 0, 0xee,
        ],
        &[1, 0xea, 0x07, 12, 28, 23, 59, 58, 1],
        &[0x99; 32],
        &[0x11; 16],
        &[4, 0, 0, 0, b'T', 0, b'e', 0, b's', 0, b't', 0, 3, 0, 0, 0],
        &[4, 0, 0, 0, 1, 2, 3, 4, 0, 0],
    ]
    .concat();
    let hash = sha256(&expected);
    expected.extend(hash);
    let (generation, data) = Stored::to_file(STORE, number(2, 5), &about, &content).unwrap();
    assert_eq!(data, expected);
    assert_eq!(generation.hash, [&[1][..], &hash].concat());
    let stored = Stored::from_bytes(&data).unwrap();
    assert_eq!(stored.generation, generation);
    assert_eq!((stored.about, stored.content), (about, content));
}

/// `data` with a correct hash, so that only the content can be wrong.
fn with_hash(data: &[u8]) -> Vec<u8> {
    [data, &sha256(data)].concat()
}

#[test]
fn no_damage_is_accepted() {
    let (about, content) = known();
    let (_, data) = Stored::to_file(STORE, number(2, 5), &about, &content).unwrap();
    for len in 0..data.len() {
        let expected = match len {
            0..12 => FormatError::NotVariables,
            _ => FormatError::Hash,
        };
        assert_eq!(Stored::from_bytes(&data[..len]), Err(expected), "{len}");
    }
    for position in 0..data.len() {
        for bit in 0..8 {
            let mut data = data.clone();
            data[position] ^= 1 << bit;
            let expected = match position {
                0..8 => FormatError::NotVariables,
                8..12 => FormatError::Version(u32::from_le_bytes(data[8..12].try_into().unwrap())),
                _ => FormatError::Hash,
            };
            assert_eq!(Stored::from_bytes(&data), Err(expected), "{position}");
        }
    }
    // The end of the content is known too, and not only that of the file.
    let content = &data[..data.len() - 32];
    let longer = with_hash(&[content, &[0]].concat());
    let error = FormatError::Content(Error::ExtraData);
    assert_eq!(Stored::from_bytes(&longer), Err(error));
    for len in 12..content.len() {
        let result = Stored::from_bytes(&with_hash(&content[..len]));
        let error = FormatError::Content(Error::Truncated);
        assert_eq!(result, Err(error), "{len}");
    }
}

/// Whatever has a correct hash is read without a panic, and gives the same bytes again.
#[test]
fn changed_bytes_with_a_correct_hash_are_harmless() {
    let (about, content) = known();
    let (_, data) = Stored::to_file(STORE, number(2, 5), &about, &content).unwrap();
    let content = &data[..data.len() - 32];
    let mut accepted = 0;
    for position in 12..content.len() {
        for value in [0, 1, 2, 0x7f, 0x80, 0xff] {
            let mut data = content.to_vec();
            data[position] = value;
            let data = with_hash(&data);
            let Ok(stored) = Stored::from_bytes(&data) else {
                continue;
            };
            accepted += 1;
            let Stored {
                generation,
                about,
                content,
            } = stored;
            let again = Stored::to_file(generation.store, generation.number, &about, &content);
            assert_eq!(again.unwrap(), (generation, data));
        }
    }
    assert!(accepted > 100);
}

/// Neither writes it nor reads it.
fn is_refused(about: &About, content: &Content, expected: &'static str) {
    let error = Err(Error::Value(expected));
    let result = Stored::to_file(STORE, number(1, 1), about, content);
    assert_eq!(result.map(|_| ()), error, "{content:?}");
}

fn is_accepted(content: &Content) -> usize {
    let (_, data) = Stored::to_file(STORE, number(1, 1), &about(Reason::Guest), content).unwrap();
    assert_eq!(&Stored::from_bytes(&data).unwrap().content, content);
    data.len()
}

#[test]
fn impossible_variables_are_refused() {
    let with = |change: &dyn Fn(&mut Variable)| {
        let mut content = known().1;
        change(&mut content.variables[0]);
        content
    };
    is_accepted(&with(&|_| {}));
    let name = "the name of a variable";
    let len = "the length of a variable";
    let attributes = "the attributes of a variable";
    let signature = "the signature of a variable without signatures";
    let time = "the time of a signature";
    type Change<'a> = &'a dyn Fn(&mut Variable);
    let changes: &[(Change<'_>, &'static str)] = &[
        (&|v| v.name.clear(), name),
        (&|v| v.name = vec![0x41, 0], name),
        (&|v| v.value.clear(), len),
        (&|v| v.value = vec![1; 65_455], len),
        (&|v| v.attributes = 0x26, attributes),
        (&|v| v.attributes = 0x25, attributes),
        (&|v| v.attributes = 0x37, attributes),
        (&|v| v.attributes = 0x67, attributes),
        (&|v| v.attributes = 0xa7, attributes),
        (&|v| v.attributes = 0x8000_0027, attributes),
        (&|v| v.attributes = 0x07, signature),
        (
            &|v| {
                v.attributes = 0x07;
                v.time = None;
            },
            signature,
        ),
        (&|v| v.time = Some(Time { year: 1899, ..TIME }), time),
        (
            &|v| {
                v.time = Some(Time {
                    year: 10_000,
                    ..TIME
                })
            },
            time,
        ),
        (&|v| v.time = Some(Time { month: 0, ..TIME }), time),
        (&|v| v.time = Some(Time { month: 13, ..TIME }), time),
        (&|v| v.time = Some(Time { day: 0, ..TIME }), time),
        (&|v| v.time = Some(Time { day: 32, ..TIME }), time),
        (&|v| v.time = Some(Time { hour: 24, ..TIME }), time),
        (&|v| v.time = Some(Time { minute: 60, ..TIME }), time),
        (&|v| v.time = Some(Time { second: 60, ..TIME }), time),
    ];
    for (change, expected) in changes {
        is_refused(&about(Reason::Guest), &with(*change), expected);
    }
    // Just inside: two units of the name and the zero need 6 bytes.
    is_accepted(&with(&|v| v.value = vec![1; 65_454]));
    is_accepted(&with(&|v| v.attributes = 0x2f));
    is_accepted(&with(&|v| v.attributes = 0x21));
    is_accepted(&with(&|v| v.time = None));
    is_accepted(&with(&|v| v.signer = None));

    let order = "variables in the wrong order";
    let mut wrong = known().1;
    wrong.variables.reverse();
    is_refused(&about(Reason::Guest), &wrong, order);
    let mut twice = known().1;
    twice.variables[1] = twice.variables[0].clone();
    is_refused(&about(Reason::Guest), &twice, order);

    for note in ["a\nb", "\u{1b}[31m", "\u{85}"] {
        let about = About {
            note: note.into(),
            ..about(Reason::Guest)
        };
        is_refused(&about, &content(1), "the text about a generation");
    }
}

/// Each limit, and one more than it.
#[test]
fn a_store_can_have_as_much_as_the_limits_say() {
    let full = full_content(1);
    let len = is_accepted(&full);
    assert!(len > 510 << 10 && len <= MAX_LEN, "{len}");
    let by = about(Reason::Guest);

    let mut more = full.clone();
    more.variables[1023].value.extend([1; 400]);
    is_refused(&by, &more, "the size of the variables");
    let mut more = content(1);
    more.variables[0].guid = [0; 16];
    let mut limited = full.clone();
    limited.settings.limits.key_bytes = 130_000;
    is_refused(&by, &limited, "the size of the keys");

    // Small ones, so that only their number counts.
    let mut many = content(1);
    let one = many.variables[0].clone();
    many.variables = (0..1024_u32)
        .map(|i| Variable {
            name: format!("{i:04}").encode_utf16().collect(),
            ..one.clone()
        })
        .collect();
    is_accepted(&many);
    let mut last = one.clone();
    last.name = vec![0xffff];
    many.variables.push(last);
    is_refused(&by, &many, "the number of variables");

    // The exact size counts.
    let mut exact = content(1);
    let len = exact.variables[0].stored_len();
    exact.settings.limits.runtime_bytes = 0;
    exact.settings.limits.other_bytes = len as u32;
    is_accepted(&exact);
    exact.settings.limits.other_bytes = len as u32 - 1;
    is_refused(&by, &exact, "the size of the variables");
    // That of a key too.
    let mut exact = content(1);
    exact.variables[0].guid = SECURITY;
    exact.variables[0].name = vec![0x64, 0x62];
    assert!(exact.variables[0].is_key());
    let len_of_key = exact.variables[0].stored_len() as u32;
    exact.settings.limits.key_bytes = len_of_key;
    is_accepted(&exact);
    exact.settings.limits.key_bytes = len_of_key - 1;
    is_refused(&by, &exact, "the size of the keys");
    let empty = Content {
        variables: vec![],
        ..content(1)
    };
    assert_eq!(is_accepted(&content(1)) - is_accepted(&empty), len);
    let mut signed = known().1;
    signed.variables.truncate(1);
    assert_eq!(
        is_accepted(&signed) - is_accepted(&empty),
        signed.variables[0].stored_len()
    );

    let limits: &[&dyn Fn(&mut Limits)] = &[
        &|l| l.key_bytes += 1,
        &|l| l.other_bytes += 1,
        &|l| l.other_count += 1,
        &|l| l.runtime_bytes = l.other_bytes + 1,
        &|l| l.runtime_count = l.other_count + 1,
    ];
    for change in limits {
        let mut wrong = content(1);
        change(&mut wrong.settings.limits);
        is_refused(&by, &wrong, "a limit");
    }
}

#[test]
fn a_huge_file_is_not_read() {
    let mut data = file(number(1, 1), 1).1;
    data.resize(MAX_LEN + 1, 0);
    assert_eq!(Stored::from_bytes(&data), Err(FormatError::TooLong));
    data.pop();
    assert_eq!(Stored::from_bytes(&data), Err(FormatError::Hash));
}

#[test]
fn only_these_variables_are_keys() {
    let guid = |text: &str| -> [u8; 16] {
        // The first three parts are numbers, which are little endian in memory.
        let hex: String = text.chars().filter(|c| *c != '-').collect();
        let mut bytes: Vec<u8> = (0..16)
            .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
            .collect();
        bytes[..4].reverse();
        bytes[4..6].reverse();
        bytes[6..8].reverse();
        bytes.try_into().unwrap()
    };
    let global = guid("8be4df61-93ca-11d2-aa0d-00e098032b8c");
    let security = guid("d719b2cb-3d3a-4596-a3bc-dad00e67656f");
    for (guid, name, expected) in [
        (global, "PK", true),
        (global, "KEK", true),
        (global, "db", false),
        (global, "BootOrder", false),
        (security, "db", true),
        (security, "dbx", true),
        (security, "dbt", false),
        (security, "PK", false),
        ([0; 16], "PK", false),
    ] {
        let mut variable = content(1).variables.remove(0);
        variable.guid = guid;
        variable.name = name.encode_utf16().collect();
        assert_eq!(variable.is_key(), expected, "{name}");
    }
}
