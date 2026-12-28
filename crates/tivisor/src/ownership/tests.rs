use super::*;
use crate::saved::format::crc32;
use crate::saved::{ItemError, SavedId};

#[cfg(not(miri))]
mod files;
mod rules;
#[cfg(not(miri))]
mod stores;
mod variables;

fn generation(owner: u64, sequence: u64, hash: &[u8]) -> Generation {
    Generation {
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

/// The same as [`full`], byte for byte, in pieces.
fn full_bytes() -> [Vec<u8>; 7] {
    [
        owner_bytes(),
        vec![
            1, 1, 1, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0x21, 0x22, 0x23,
        ],
        vec![
            1, 2, 1, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0x24,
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
    for (contents, bytes) in [(full(), full_bytes()), (empty(), empty_bytes)] {
        let expected = data(&bytes);
        let record = Record::from_bytes(&expected).unwrap();
        assert_eq!(record.contents(), &contents);
        assert_eq!(record.revision().to_string(), "09".repeat(16));
        assert_eq!(record.to_bytes().unwrap(), expected);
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
    assert_eq!(data.len(), 507);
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
    let changes: [(Change, RecordError); 7] = [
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

    let hash = |len: u32| [&[1][..], &number, &number, &len.to_le_bytes()].concat();
    assert_eq!(with(2, &hash(0)), value("a generation has no hash"));
    assert_eq!(with(2, &hash(65)), too_many(65, 64));
    assert_eq!(with(2, &[2]), value("a flag that is neither 0 nor 1"));

    assert_eq!(with(3, &[1]), value("a saved state of a VM that is in use"));
    for usage in [0, 3, 255] {
        assert_eq!(with(3, &[usage]), value("the usage"));
    }
    assert_eq!(with(5, &[1, 0, 0, 0]), value("a rollback of nothing"));
    assert_eq!(
        with(5, &[1, 2, 0, 0]),
        value("a flag that is neither 0 nor 1")
    );
    assert_eq!(with(6, &[1; 16]), content(ItemError::Truncated));
    assert_eq!(with(6, &[2]), value("a flag that is neither 0 nor 1"));
    assert_eq!(with(6, &[0, 0]), content(ItemError::ExtraData));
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
