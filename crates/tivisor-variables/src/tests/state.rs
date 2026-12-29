//! What the saved data have about the variables.

use tivisor_common::codec;
use tivisor_common::variables::{MAX_SAVED, Phase, Saved};

use super::requests::{Random, VENDOR};
use super::rules::{empty, id, set};
use super::*;
use crate::policy::{Lock, Policy, State};
use crate::rules::{MAX_VOLATILE_COUNT, Variables};
use crate::state::{load, save};

const NV: u32 = 1;
const BS: u32 = 2;
const RT: u32 = 4;

fn generation(content: &Content) -> Generation {
    Stored::to_file(STORE, number(3, 4), &about(Reason::Guest), content)
        .unwrap()
        .0
}

fn saved(variables: &Variables) -> Saved {
    let generation = generation(variables.content());
    save(&generation, &about(Reason::Guest), variables).unwrap()
}

/// Something of everything.
fn some() -> Variables {
    let mut variables = Variables::new(empty());
    set(&mut variables, &id("Kept"), NV | BS | RT, b"value").unwrap();
    set(&mut variables, &id("Lost"), BS | RT, b"other").unwrap();
    let policy = Policy {
        id: id("P#"),
        min: 1,
        max: 2,
        required: NV,
        forbidden: RT,
        lock: Lock::State(Box::new(State {
            id: id("Lost"),
            value: 7,
        })),
    };
    variables.policies().add(policy).unwrap();
    variables.policies().lock(id("L")).unwrap();
    variables
}

/// As much of everything as a guest can have.
fn full() -> Variables {
    let limits = Limits::MAX;
    let mut variables = Variables::new(empty());
    let fill = |variables: &mut Variables, attributes, count: u32, bytes: usize| {
        let each = bytes / count as usize;
        for i in 0..count {
            let id = id(&format!("{attributes}{i:04}"));
            let free = variables.room(attributes).unwrap().free as usize;
            // The GUID, the name, the attributes, three lengths and two flags.
            let fixed = 16 + 4 + 10 + 4 + 4 + 2;
            let len = if i + 1 == count { free } else { each } - fixed;
            set(variables, &id, attributes, &vec![i as u8 | 1; len]).unwrap();
        }
        assert_eq!(variables.room(attributes).unwrap().free, 0);
    };
    let (count, bytes) = (limits.other_count, limits.other_bytes as usize);
    fill(&mut variables, NV | BS | RT, count, bytes);
    fill(
        &mut variables,
        BS | RT,
        MAX_VOLATILE_COUNT as u32,
        256 << 10,
    );
    // 64 KiB in 512 locks, with 20 bytes and the name each.
    for i in 0..512 {
        let name = format!("{i:054}");
        variables.policies().lock(id(&name)).unwrap();
    }
    let more = variables.policies().lock(id("x"));
    assert!(more.is_err());
    variables
}

#[test]
fn saved_variables_are_the_same_again() {
    for phase in Phase::ALL {
        for mut variables in [Variables::new(empty()), some(), full()] {
            variables.set_phase(phase);
            let saved = saved(&variables);
            assert_eq!(saved.phase, phase);
            let loaded = load(&saved).unwrap();
            assert_eq!(loaded.variables, variables);
            assert_eq!(loaded.generation, generation(variables.content()));
            assert_eq!(loaded.about, about(Reason::Guest));
        }
    }
}

/// A VM can always be saved.
#[test]
fn the_most_that_a_guest_can_have_fits_into_saved_data() {
    let saved = saved(&full());
    let mut message = Vec::new();
    codec::Item::<codec::Error>::write(&saved, &mut message).unwrap();
    println!("{} of {MAX_SAVED} bytes", message.len());
    assert!(message.len() > 700 << 10 && message.len() <= MAX_SAVED);
}

/// Whoever changes saved data can give the guest other variables, but nothing impossible.
#[test]
fn changed_saved_data_are_refused_or_possible() {
    let mut random = Random(75);
    let good = saved(&some());
    let len = good.state.len();
    let (mut accepted, mut refused) = (0, 0);
    let mut check = |state: Vec<u8>| {
        let changed = Saved {
            state,
            ..good.clone()
        };
        match load(&changed) {
            Ok(loaded) => {
                accepted += 1;
                // What was accepted is what is saved again.
                let again = save(&loaded.generation, &loaded.about, &loaded.variables).unwrap();
                assert_eq!(again, changed);
            }
            Err(text) => {
                refused += 1;
                assert!(text.is_ascii() && text.len() < 300);
            }
        }
    };
    for end in 0..len {
        check(good.state[..end].into());
    }
    check([&good.state[..], &[0]].concat());
    for at in 0..len {
        for bit in 0..8 {
            let mut state = good.state.clone();
            state[at] ^= 1 << bit;
            check(state);
        }
    }
    for _ in 0..100_000 {
        let mut state = good.state.clone();
        for _ in 0..=random.below(4) {
            let at = random.below(len);
            state[at] = random.one(&[0, 1, 0xff, random.0 as u8]);
        }
        check(state);
    }
    println!("{accepted} accepted, {refused} refused");
    assert!(accepted > 1_000 && refused > 50_000);
}

/// Each of them would give the guest something that it could not have made, or show something wrong.
#[test]
fn impossible_saved_data_are_refused() {
    let with = |change: &dyn Fn(&mut Variables), phase| {
        let mut variables = some();
        change(&mut variables);
        variables.set_phase(phase);
        let mut saved = saved(&variables);
        saved.phase = variables.phase();
        saved
    };
    let good = with(&|_| {}, Phase::EndOfDxe);
    assert!(load(&good).is_ok());

    let refuse = |saved: Saved, expected: &str| {
        let text = load(&saved).unwrap_err();
        assert!(text.contains(expected), "{text}");
    };
    let mut other = good.clone();
    other.phase = Phase::Runtime;
    refuse(other, "phase");
    let mut other = good.clone();
    other.generation.number.sequence += 1;
    refuse(other, "another generation");
    let mut other = good.clone();
    other.generation.store = StoreId::from_bytes([1; 16]);
    refuse(other, "another generation");
    let mut other = good.clone();
    other.state[0] = 2;
    refuse(other, "version");

    // Keys, reserved names, and other variables with signatures.
    let add = |guid, name: &'static str, attributes| {
        move |variables: &mut Variables| {
            let mut content = variables.content().clone();
            content.variables.push(Variable {
                guid,
                name: name.encode_utf16().collect(),
                attributes,
                value: vec![1],
                time: None,
                signer: None,
            });
            content.variables.sort_by_key(|v| (v.guid, v.name.clone()));
            variables.replace(content);
        }
    };
    let global = crate::names::GLOBAL;
    for (guid, name) in [
        (global, "PK"),
        (global, "KEK"),
        (SECURITY, "db"),
        (SECURITY, "dbx"),
        (SECURITY, "dbt"),
    ] {
        refuse(with(&add(guid, name, NV | BS | RT), Phase::Start), "signed");
    }
    refuse(
        with(&add([1; 16], "x", NV | BS | RT | 0x20), Phase::Start),
        "signed",
    );
    for name in ["SetupMode", "SecureBoot", "AuditMode", "VendorKeysNv"] {
        refuse(
            with(&add(global, name, NV | BS | RT), Phase::Start),
            "never be stored",
        );
    }
    // `SecureBoot` is the byte after the version, the file with its length, and the phase. It can be 1
    // without an owner, who may be gone since the last reset, but not against the settings.
    for setting in [true, false] {
        let mut content = empty();
        content.settings.secure_boot = setting;
        let mut saved = saved(&Variables::new(content));
        let len = u32::from_le_bytes(saved.state[4..8].try_into().unwrap());
        let at = 8 + len as usize + 1;
        assert_eq!(saved.state[at], 0);
        saved.state[at] = 1;
        match setting {
            true => assert!(load(&saved).is_ok()),
            false => refuse(saved, "against the settings"),
        }
    }
    // It is volatile already.
    let twice = add(VENDOR, "Lost", NV | BS);
    refuse(with(&twice, Phase::Start), "twice");
}
