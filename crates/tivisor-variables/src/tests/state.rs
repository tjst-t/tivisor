//! What the saved data have about the variables.

use tivisor_common::codec;
use tivisor_common::variables::{MAX_SAVED, Phase, Saved};

use super::requests::{self, Random, VENDOR, error};
use super::rules::{empty, id, set};
use super::*;
use crate::names::{Id, MAX_NAME};
use crate::policy::{Lock, Policy, State};
use crate::results::Refused;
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

pub(super) fn saved(variables: &Variables) -> Saved {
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

/// What the guest can lock or name in a policy can be saved. A longer name is one that no variable can
/// have.
#[test]
fn the_longest_names_can_be_saved() {
    let mut variables = Variables::new(empty());
    let lock = |variables: &mut Variables, len: usize| {
        let name = requests::text(&"n".repeat(len));
        let request = requests::lock(name.len() as u64, &name);
        super::guest::result(variables, &request)
    };
    // The longest one that the device accepts has 32,735 characters.
    for len in MAX_NAME + 1..=32_735 {
        assert_eq!(lock(&mut variables, len), error(9));
        assert_eq!(variables, Variables::new(empty()));
    }
    assert_eq!(MAX_NAME, 32_728);
    assert_eq!(lock(&mut variables, MAX_NAME), 0);
    assert_eq!(load(&saved(&variables)).unwrap().variables, variables);
    // A variable can have this name, and the lock is for it.
    let longest = id(&"n".repeat(MAX_NAME));
    set(&mut variables, &longest, NV | BS | RT, &[1]).unwrap();
    assert_eq!(load(&saved(&variables)).unwrap().variables, variables);
    variables.set_phase(Phase::EndOfDxe);
    let result = set(&mut variables, &longest, NV | BS | RT, &[2]);
    assert_eq!(result, Err(Refused::Locked));

    // The names of a policy, and of the variable that its lock depends on. Whole requests are too short
    // for this, but an entry is not.
    for is_state in [false, true] {
        let policy = |len: usize| {
            let long = requests::text(&"n".repeat(len));
            let mut entry = requests::entry();
            if is_state {
                entry.lock = 3;
                entry.state = [&VENDOR[..], &[1, 0], &long].concat();
                entry.name = Vec::new();
            } else {
                entry.name = long;
            }
            Policy::from_guest(&entry.bytes())
        };
        assert_eq!(policy(MAX_NAME + 1), Err(Refused::Policy));
        let mut variables = Variables::new(empty());
        variables.policies().add(policy(MAX_NAME).unwrap()).unwrap();
        assert_eq!(load(&saved(&variables)).unwrap().variables, variables);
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
    // The value is one byte.
    for (name, attributes) in [
        ("BootOrder", NV | BS | RT),
        ("Timeout", NV | BS | RT),
        ("Boot0000", NV | BS | RT),
        ("ConIn", NV | BS),
        ("HwErrRec0000", NV | BS | 8),
    ] {
        let wrong = add(global, name, attributes);
        refuse(with(&wrong, Phase::Start), "UEFI does not allow");
    }
    // With these attributes, the guest would remove it.
    for attributes in [NV, NV | 8] {
        let wrong = add([1; 16], "x", attributes);
        refuse(with(&wrong, Phase::Start), "UEFI does not allow");
    }
    let right = add(global, "ConIn", NV | BS | RT);
    assert!(load(&with(&right, Phase::Start)).is_ok());
}

/// Saved data as bytes, so that they can have what the product never writes.
#[derive(Clone)]
struct Raw {
    phase: Phase,
    is_closed: bool,
    policies: Vec<Policy>,
    locks: Vec<Id>,
    volatile: Vec<Variable>,
}

impl Raw {
    fn saved(&self) -> Saved {
        fn list<T>(out: &mut Vec<u8>, items: &[T], mut add: impl FnMut(&mut Vec<u8>, &T)) {
            out.extend((items.len() as u32).to_le_bytes());
            for item in items {
                add(out, item);
            }
        }
        fn add_id(out: &mut Vec<u8>, id: &Id) {
            out.extend(id.guid);
            list(out, &id.name, |out, c| out.extend(c.to_le_bytes()));
        }
        let about = about(Reason::Guest);
        let (generation, file) = Stored::to_file(STORE, number(3, 4), &about, &empty()).unwrap();
        let mut out = 1_u32.to_le_bytes().to_vec();
        list(&mut out, &file, |out, byte| out.push(*byte));
        // `SecureBoot` comes after the phase.
        out.extend([self.phase as u8, 0, u8::from(self.is_closed)]);
        list(&mut out, &self.policies, |out, policy| {
            add_id(out, &policy.id);
            for number in [policy.min, policy.max, policy.required, policy.forbidden] {
                out.extend(number.to_le_bytes());
            }
            match &policy.lock {
                Lock::Never => out.push(0),
                Lock::Always => out.push(1),
                Lock::Created => out.push(2),
                Lock::State(state) => {
                    out.push(3);
                    add_id(out, &state.id);
                    out.push(state.value);
                }
            }
        });
        list(&mut out, &self.locks, add_id);
        list(&mut out, &self.volatile, |out, variable| {
            let name = variable.name.clone();
            let guid = variable.guid;
            add_id(out, &Id { guid, name });
            out.extend(variable.attributes.to_le_bytes());
            list(out, &variable.value, |out, byte| out.push(*byte));
        });
        Saved {
            generation,
            phase: self.phase,
            state: out,
        }
    }
}

/// The part of the saved data that is not in the store has the same limits as the guest. Each case has
/// one thing that is wrong.
#[test]
fn impossible_volatile_variables_and_policies_are_refused() {
    use crate::names::GLOBAL;
    let volatile = |guid, name: &str, attributes, value: &[u8]| Variable {
        guid,
        name: name.encode_utf16().collect(),
        attributes,
        value: value.into(),
        time: None,
        signer: None,
    };
    let policy = |name: &str, lock| Policy {
        id: id(name),
        min: 1,
        max: 2,
        required: NV,
        forbidden: RT,
        lock,
    };
    let state = |name: &str| {
        Lock::State(Box::new(State {
            id: id(name),
            value: 7,
        }))
    };
    let good = Raw {
        phase: Phase::EndOfDxe,
        is_closed: true,
        policies: vec![policy("P#", state("a")), policy("", Lock::Created)],
        locks: vec![id("L"), id("M")],
        volatile: vec![
            volatile(VENDOR, "a", BS, &[1]),
            volatile(VENDOR, "b", BS | RT, &[1]),
            volatile(GLOBAL, "BootCurrent", BS | RT, &[1, 0]),
        ],
    };
    // The bytes are those of the product.
    let loaded = load(&good.saved()).unwrap();
    let again = save(&loaded.generation, &loaded.about, &loaded.variables).unwrap();
    assert_eq!(again, good.saved());
    let mut open = good.clone();
    (open.phase, open.is_closed) = (Phase::Start, false);
    assert!(load(&open.saved()).is_ok());

    #[track_caller]
    fn refuse(raw: &Raw, expected: &str) {
        let text = load(&raw.saved()).unwrap_err();
        assert!(text.contains(expected), "{text}");
    }
    for phase in [Phase::EndOfDxe, Phase::ReadyToBoot, Phase::Runtime] {
        let mut raw = good.clone();
        (raw.phase, raw.is_closed) = (phase, false);
        refuse(&raw, "after the end of DXE");
    }

    let with_volatile = |volatile: &[Variable]| Raw {
        volatile: volatile.into(),
        ..good.clone()
    };
    let usual = BS | RT;
    for wrong in [
        // Names that this process makes itself, and those with signatures.
        volatile(GLOBAL, "SetupMode", usual, &[1]),
        volatile(GLOBAL, "AuditMode", usual, &[1]),
        volatile(GLOBAL, "PK", usual, &[1]),
        volatile(SECURITY, "db", usual, &[1]),
        volatile(SECURITY, "other", usual, &[1]),
        // Attributes.
        volatile(VENDOR, "x", 0, &[1]),
        volatile(VENDOR, "x", RT, &[1]),
        volatile(VENDOR, "x", NV | usual, &[1]),
        volatile(VENDOR, "x", usual | 8, &[1]),
        volatile(VENDOR, "x", usual | 0x10, &[1]),
        volatile(VENDOR, "x", usual | 0x20, &[1]),
        volatile(VENDOR, "x", usual | 0x40, &[1]),
        volatile(VENDOR, "x", usual | 0x100, &[1]),
        // Names and values.
        volatile(VENDOR, "", usual, &[1]),
        volatile(VENDOR, "x\0y", usual, &[1]),
        volatile(VENDOR, "x", usual, &[]),
        volatile(VENDOR, "x", usual, &vec![1; 65_457]),
        // What UEFI defines.
        volatile(GLOBAL, "BootCurrent", usual, &[1]),
        volatile(GLOBAL, "BootCurrent", BS, &[1, 0]),
        volatile(GLOBAL, "BootOrder", usual, &[1, 0]),
    ] {
        refuse(
            &with_volatile(&[wrong]),
            "volatile variable that is not possible",
        );
    }
    let longest = volatile(VENDOR, "x", usual, &vec![1; 65_456]);
    assert!(load(&with_volatile(&[longest]).saved()).is_ok());
    let [a, b, _] = &good.volatile[..] else {
        panic!("there are three");
    };
    let order = "volatile variables in the wrong order";
    refuse(&with_volatile(&[b.clone(), a.clone()]), order);
    refuse(&with_volatile(&[a.clone(), a.clone()]), order);
    let many = |count: usize, len| -> Vec<_> {
        let one = |i| volatile(VENDOR, &format!("{i:04}"), usual, &vec![1; len]);
        (0..count).map(one).collect()
    };
    assert!(load(&with_volatile(&many(512, 1)).saved()).is_ok());
    refuse(&with_volatile(&many(513, 1)), "513 items");
    // 256 KiB, with 38 bytes for all but the value.
    let mut full = many(8, (32 << 10) - 38);
    assert!(load(&with_volatile(&full).saved()).is_ok());
    full[7].value.push(1);
    refuse(&with_volatile(&full), "too many volatile variables");

    let with_policies = |policies: &[Policy], locks: &[Id]| Raw {
        policies: policies.into(),
        locks: locks.into(),
        ..good.clone()
    };
    let [one, two] = [policy("P", Lock::Never), policy("P", Lock::Always)];
    let twice = "two policies for the same variable";
    refuse(&with_policies(&[one, two], &[]), twice);
    refuse(&with_policies(&[], &[id("L"), id("M"), id("L")]), twice);
    refuse(&with_policies(&[], &[id("")]), "a lock without a name");
    let mut wrong = vec![policy("P", state(""))];
    type Change = fn(&mut Policy);
    let changes: [Change; 2] = [
        |policy| (policy.min, policy.max) = (3, 2),
        |policy| policy.forbidden = NV | RT,
    ];
    for change in changes {
        let mut policy = policy("P", Lock::Never);
        change(&mut policy);
        wrong.push(policy);
    }
    for policy in wrong {
        refuse(&with_policies(&[policy], &[]), "contradicts itself");
    }
    // Names that no variable can have.
    let long = "n".repeat(MAX_NAME + 1);
    let too_long = "32729 items";
    refuse(&with_policies(&[], &[id(&long)]), too_long);
    refuse(&with_policies(&[policy(&long, Lock::Never)], &[]), too_long);
    refuse(&with_policies(&[policy("P", state(&long))], &[]), too_long);
    // Both together have one limit for the number, and one for the bytes.
    let policies = |count: usize| -> Vec<_> {
        let one = |i| policy(&format!("{i:04}"), Lock::Never);
        (0..count).map(one).collect()
    };
    let locks = |count: usize| -> Vec<_> { (0..count).map(|i| id(&format!("{i:04}"))).collect() };
    assert!(load(&with_policies(&policies(256), &locks(256)).saved()).is_ok());
    refuse(
        &with_policies(&policies(257), &locks(256)),
        "too many policies",
    );
    refuse(
        &with_policies(&policies(256), &locks(257)),
        "too many policies",
    );
    let bytes = |rest: usize| [id(&"x".repeat(MAX_NAME)), id(&"y".repeat(rest))];
    assert!(load(&with_policies(&[], &bytes(20)).saved()).is_ok());
    refuse(&with_policies(&[], &bytes(21)), "too many policies");
}
