use super::*;
use crate::saved::format::crc32;
use crate::saved::{ItemError, SavedId};

#[cfg(not(miri))]
mod files;
mod rules;
#[cfg(not(miri))]
mod stores;
#[cfg(not(miri))]
mod variable_files;
mod variables;

/// All generations are in this store, unless a test needs another one.
const STORE: StoreId = StoreId::from_bytes([0x77; 16]);

fn generation(owner: u64, sequence: u64, hash: &[u8]) -> Generation {
    Generation {
        store: STORE,
        number: GenerationNumber { owner, sequence },
        hash: hash.to_vec(),
    }
}

fn host(name: &str) -> HostId {
    HostId::new(name.as_bytes()).unwrap()
}

/// With a value in every item.
fn full() -> Contents {
    Contents {
        owner: Owner {
            host: host("ab"),
            number: 0x0102,
        },
        generations: Generations {
            variables: Some(generation(0x0101, 3, &[0x21, 0x22, 0x23])),
            tpm: Some(generation(0x0102, 4, &[0x24])),
        },
        variables_chosen: false,
        usage: Usage::Stopped,
        generation_id: [0x33; 16],
        rollback: Rollback::new(true, false, true),
        saved_state: Some(SavedId([0x44; 16])),
    }
}

fn empty() -> Contents {
    Contents {
        generations: Generations::default(),
        usage: Usage::InUse,
        rollback: None,
        saved_state: None,
        ..full()
    }
}

const REVISION: [u8; 16] = [9; 16];

fn owner_bytes() -> Vec<u8> {
    vec![2, 0, 0, 0, b'a', b'b', 2, 1, 0, 0, 0, 0, 0, 0]
}

/// The start of a generation of this kind.
fn store_bytes(kind: u8) -> Vec<u8> {
    [&[kind][..], &[0x77; 16]].concat()
}

/// The same as [`full`], byte for byte, in pieces.
fn full_bytes() -> [Vec<u8>; 9] {
    [
        owner_bytes(),
        store_bytes(2),
        vec![
            1, 1, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0x21, 0x22, 0x23,
        ],
        store_bytes(2),
        vec![
            2, 1, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0x24,
        ],
        vec![2],
        vec![0x33; 16],
        vec![1, 1, 0, 1],
        [&[1][..], &[0x44; 16]].concat(),
    ]
}

/// Data with a correct header and a correct checksum.
fn data(contents: &[Vec<u8>]) -> Vec<u8> {
    let mut data = [
        &b"TVOWNER\0"[..],
        &[2, 0, 0, 0],
        &REVISION,
        &contents.concat(),
    ]
    .concat();
    data.extend(crc32(&data).to_le_bytes());
    data
}

/// The data of a record with a value in every item. After a release, nobody may change it.
#[cfg(not(miri))]
pub(crate) fn example_record() -> Vec<u8> {
    let contents = Contents {
        generation_id: std::array::from_fn(|i| 0x31 + i as u8),
        ..full()
    };
    let record = Record::from_bytes(&data(&full_bytes())).unwrap();
    record.with_contents(contents).to_bytes().unwrap()
}

#[test]
fn the_bytes_are_as_documented() {
    let empty_bytes = [
        owner_bytes(),
        vec![0],
        vec![0],
        vec![1],
        vec![0x33; 16],
        vec![0],
        vec![0],
    ];
    let chosen = Contents {
        variables_chosen: true,
        saved_state: None,
        ..full()
    };
    let mut chosen_bytes = full_bytes();
    chosen_bytes[1] = store_bytes(3);
    chosen_bytes[8] = vec![0];
    for (contents, bytes) in [
        (full(), &full_bytes()[..]),
        (empty(), &empty_bytes),
        (chosen, &chosen_bytes),
    ] {
        let expected = data(bytes);
        let record = Record::from_bytes(&expected).unwrap();
        assert_eq!(record.contents(), &contents);
        assert_eq!(record.revision().to_string(), "09".repeat(16));
        assert_eq!(record.to_bytes().unwrap(), expected);
    }
}

/// Records that the published commit 92a0b9b1 has written, before generations had a [`StoreId`].
///
/// Whoever does not keep UEFI variables can go on using them, and gets the same bytes again. No command
/// could create one with a generation. Such a record is always refused, and never understood as something
/// else.
#[test]
fn records_from_before_the_store_id_stay_the_same() {
    let bytes = |text: &str| {
        let text = text
            .replace('H', &"5a".repeat(32))
            .replace('I', &"33".repeat(16))
            .replace(
                'G',
                &format!(
                    "010000000000000001000000000000002100000001{}",
                    "5b".repeat(32)
                ),
            )
            .replace('S', &"44".repeat(16));
        let pairs = text.as_bytes().chunks(2);
        let byte = |pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap();
        pairs.map(byte).collect::<Vec<u8>>()
    };
    let new = Contents::of_new_vm(HostId::new(&[0x5a; 32]).unwrap(), [0x33; 16], None);
    for (contents, text) in [
        (
            new.clone(),
            "54564f574e45520002000000f3a6c3153bd28f7b03fda8676e60772a20000000H0100000000000000\
             000002I00000ea9d48e",
        ),
        (
            Contents {
                usage: Usage::InUse,
                ..new.clone()
            },
            "54564f574e455200020000007f6cc9eda3f400079d6e420a23bc7a4020000000H0100000000000000\
             000001I00002b78f2be",
        ),
        (
            Contents {
                rollback: Rollback::new(true, false, false),
                ..new.clone()
            },
            "54564f574e4552000200000064de42d208c03f8b1c86408cbff2fc2220000000H0100000000000000\
             000002I01010000002232358c",
        ),
        (
            Contents {
                saved_state: Some(SavedId([0x44; 16])),
                ..new
            },
            "54564f574e455200020000006cbcfcd7bf77bb73e71fe829f115da6620000000H0100000000000000\
             000002I0001Sfc861a44",
        ),
    ] {
        let data = bytes(text);
        let record = Record::from_bytes(&data).unwrap();
        assert_eq!(record.contents(), &contents);
        assert_eq!(record.to_bytes().unwrap(), data);
    }
    let refused = ItemError::Value("the kind of a generation");
    for text in [
        "54564f574e45520002000000589b95c22ab5db1a299c0d1b4e7e876920000000H0100000000000000\
         01G0002I000056e7e8c6",
        "54564f574e45520002000000b225389ced7cb91a30c8f65d668507e120000000H0100000000000000\
         0001G02I0000856e8e43",
        "54564f574e455200020000004c0b376c80a7f1cc4c1e209535731a7320000000H0100000000000000\
         01G01G02I00002eae255d",
    ] {
        let result = Record::from_bytes(&bytes(text));
        assert_eq!(result, Err(RecordError::Content(refused)));
    }
}

#[test]
fn each_record_has_its_own_revision() {
    let [a, b] = [(); 2].map(|()| Record::new(full()).unwrap());
    assert_eq!(a.contents(), b.contents());
    assert_ne!(a.revision(), b.revision());
}

#[test]
fn the_longest_record_is_accepted() {
    let long = Generation {
        hash: vec![1; 64],
        ..generation(u64::MAX, u64::MAX, &[])
    };
    let contents = Contents {
        owner: Owner {
            host: HostId::new(&[0; 255]).unwrap(),
            number: u64::MAX,
        },
        generations: Generations {
            variables: Some(long.clone()),
            tpm: Some(long),
        },
        ..full()
    };
    let record = Record::new(contents).unwrap();
    let data = record.to_bytes().unwrap();
    // The document has this number.
    assert_eq!(data.len(), 539);
    assert_eq!(Record::from_bytes(&data), Ok(record));
}

#[test]
fn the_name_of_a_host_has_limits() {
    assert_eq!(HostId::new(&[]), None);
    assert_eq!(HostId::new(&[1; 256]), None);
    let name = [1; 255];
    assert_eq!(HostId::new(&name).unwrap().as_bytes(), name);
    assert_eq!(host("a\n\"\u{e9}").to_string(), r#""a\n\"\xc3\xa9""#);
}

#[test]
fn wrong_contents_are_neither_read_nor_written() {
    let value = |text| RecordError::Content(ItemError::Value(text));
    type Change = fn(&mut Contents);
    let changes: [(Change, RecordError); 9] = [
        (
            |c| c.owner.number = 0,
            value("the number of the owner is 0"),
        ),
        (
            // A generation of the owner itself is correct, as `full` shows.
            |c| c.owner.number = 0x0101,
            value("a generation of a later owner"),
        ),
        (
            |c| c.usage = Usage::InUse,
            value("a saved state of a VM that is in use"),
        ),
        (
            |c| c.variables_chosen = true,
            value("a saved state and a choice of variables"),
        ),
        (
            |c| {
                c.variables_chosen = true;
                c.saved_state = None;
                c.generations.variables = None;
            },
            value("a choice of no variables"),
        ),
        (
            |c| c.generations.variables = Some(generation(0x0103, 0, &[1])),
            value("a generation of a later owner"),
        ),
        (
            |c| c.generations.variables = Some(generation(0, 1, &[1])),
            value("a generation without an owner"),
        ),
        (
            |c| c.generations.tpm = Some(generation(1, 1, &[])),
            value("a generation has no hash"),
        ),
        (
            |c| c.generations.tpm = Some(generation(1, 1, &[1; 65])),
            RecordError::Content(ItemError::TooMany { count: 65, max: 64 }),
        ),
    ];
    for (change, error) in &changes {
        let mut contents = full();
        change(&mut contents);
        match Record::new(contents) {
            Err(StoreError::Record(e)) => assert_eq!(e, *error),
            other => panic!("{other:?} instead of {error:?}"),
        }
    }
    assert_eq!(Rollback::new(false, false, false), None);
}

#[test]
fn wrong_data_are_rejected() {
    let with = |index: usize, bytes: &[u8]| {
        let mut parts = full_bytes();
        parts[index] = bytes.to_vec();
        Record::from_bytes(&data(&parts))
    };
    let value = |text| Err(RecordError::Content(ItemError::Value(text)));
    let content = |error| Err(RecordError::Content(error));
    let number = [1, 0, 0, 0, 0, 0, 0, 0];

    let host =
        |len: u32, bytes: usize| [&len.to_le_bytes()[..], &vec![b'x'; bytes], &[9; 8]].concat();
    assert_eq!(with(0, &host(0, 0)), value("the host has no name"));
    assert!(with(0, &host(255, 255)).is_ok());
    let too_many = |count, max| content(ItemError::TooMany { count, max });
    assert_eq!(with(0, &host(256, 256)), too_many(256, 255));
    assert_eq!(with(0, &host(u32::MAX, 0)), too_many(0xffff_ffff, 255));
    assert_eq!(with(0, &host(200, 0)), content(ItemError::Truncated));

    let hash = |len: u32| [&number[..], &number, &len.to_le_bytes()].concat();
    assert_eq!(with(4, &hash(0)), value("a generation has no hash"));
    assert_eq!(with(4, &hash(65)), too_many(65, 64));
    for kind in [1, 4, 255] {
        assert_eq!(with(1, &[kind]), value("the kind of a generation"));
        assert_eq!(with(3, &[kind]), value("the kind of a generation"));
    }
    let chosen = value("a saved state and a choice of variables");
    assert_eq!(with(1, &store_bytes(3)), chosen);
    assert_eq!(with(3, &store_bytes(3)), value("a choice of a TPM"));

    assert_eq!(with(5, &[1]), value("a saved state of a VM that is in use"));
    for usage in [0, 3, 255] {
        assert_eq!(with(5, &[usage]), value("the usage"));
    }
    assert_eq!(with(7, &[1, 0, 0, 0]), value("a rollback of nothing"));
    assert_eq!(
        with(7, &[1, 2, 0, 0]),
        value("a flag that is neither 0 nor 1")
    );
    assert_eq!(with(8, &[1; 16]), content(ItemError::Truncated));
    assert_eq!(with(8, &[2]), value("a flag that is neither 0 nor 1"));
    assert_eq!(with(8, &[0, 0]), content(ItemError::ExtraData));
}

#[test]
fn a_wrong_frame_is_rejected() {
    let good = data(&full_bytes());
    for len in 0..good.len() {
        let expected = match len {
            0..12 => RecordError::NotRecord,
            _ => RecordError::Checksum,
        };
        assert_eq!(Record::from_bytes(&good[..len]), Err(expected), "{len}");
    }
    let mut longer = good.clone();
    longer.push(0);
    assert_eq!(Record::from_bytes(&longer), Err(RecordError::Checksum));
    longer.resize(1024, 0);
    assert_eq!(Record::from_bytes(&longer), Err(RecordError::Checksum));
    longer.push(0);
    assert_eq!(Record::from_bytes(&longer), Err(RecordError::TooLong));

    for bit in 0..good.len() * 8 {
        let mut changed = good.clone();
        changed[bit / 8] ^= 1 << (bit % 8);
        let expected = match bit / 8 {
            0..8 => RecordError::NotRecord,
            8..12 => RecordError::Version {
                found: 2 ^ (1 << (bit - 64)),
                supported: 2,
            },
            _ => RecordError::Checksum,
        };
        assert_eq!(Record::from_bytes(&changed), Err(expected), "bit {bit}");
    }
}

/// xorshift64.
fn random(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

/// Reads damaged data with a correct checksum, so that everything behind it is reached.
#[test]
fn random_data_do_not_panic() {
    let mut state = 0x1234_5678_9abc_def1;
    let good = data(&full_bytes());
    let mut accepted = 0;
    for _ in 0..if cfg!(miri) { 100 } else { 100_000 } {
        let mut data = good[..good.len() - 4].to_vec();
        for _ in 0..=random(&mut state) % 4 {
            let at = 12 + random(&mut state) as usize % (data.len() - 12);
            data[at] = random(&mut state) as u8;
        }
        match random(&mut state) % 4 {
            0 => data.truncate(12 + random(&mut state) as usize % (data.len() - 12)),
            1 => data.extend((0..random(&mut state) % 700).map(|i| i as u8)),
            _ => {}
        }
        data.extend(crc32(&data).to_le_bytes());
        if let Ok(record) = Record::from_bytes(&data) {
            accepted += 1;
            assert_eq!(record.to_bytes().unwrap(), data);
        }
        let noise: Vec<u8> = (0..random(&mut state) % 64)
            .map(|_| random(&mut state) as u8)
            .collect();
        assert_eq!(Record::from_bytes(&noise), Err(RecordError::NotRecord));
    }
    assert!(accepted > 0, "no data got past the checks");
}
