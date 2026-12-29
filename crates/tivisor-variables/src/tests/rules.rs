//! The rules for changes, compared with a second version of them.
//!
//! The product goes through conditions in an order and stops at the first one. This version collects
//! everything that is wrong with a change, as the tables in 07-variable-interface.md (3 to 6) and
//! 06-variable-service.md (11) say it, and has a simple map instead of sorted lists. The result of the
//! product has to be one of the collected ones, and success only if there are none.

use std::collections::{BTreeMap, BTreeSet};

use tivisor_common::variables::Phase;

use super::requests::{Random, VENDOR};
use super::*;
use crate::names::{GLOBAL, Id};
use crate::policy::{Lock, Policy, State};
use crate::results::Refused;
use crate::rules::{Change, MAX_VOLATILE_BYTES, MAX_VOLATILE_COUNT, Variables};

const NV: u32 = 1;
const BS: u32 = 2;
const RT: u32 = 4;
const HR: u32 = 8;
const AT: u32 = 0x20;
const APPEND: u32 = 0x40;

pub(super) fn empty() -> Content {
    Content {
        variables: Vec::new(),
        ..content(0)
    }
}

pub(super) fn id(name: &str) -> Id {
    Id::new(VENDOR, name)
}

/// Makes a change, and stores it if necessary.
pub(super) fn set(
    variables: &mut Variables,
    id: &Id,
    attributes: u32,
    value: &[u8],
) -> Result<(), Refused> {
    if let Change::Store(content) = variables.set(id, attributes, value)? {
        variables.replace(content);
    }
    Ok(())
}

type Known = BTreeMap<Id, (u32, Vec<u8>)>;

/// What the documents say, for variables without signatures.
#[derive(Clone)]
struct Model {
    variables: Known,
    phase: Phase,
    policies: Vec<Policy>,
    locks: BTreeSet<Id>,
    limits: Limits,
}

/// How many bytes a variable counts, with its lengths, attributes and flags.
fn counted(id: &Id, value: &[u8]) -> usize {
    16 + 4 + 2 * id.name.len() + 4 + 4 + value.len() + 1 + 1
}

/// What the table in 07-variable-interface.md (5) says about a VM without a PK.
fn derived(id: &Id) -> Option<Vec<u8>> {
    let is = |guid, name: &str| *id == Id::new(guid, name);
    if is(GLOBAL, "SetupMode") {
        return Some(vec![1]);
    }
    let is_zero = is(GLOBAL, "SecureBoot")
        || is(GLOBAL, "VendorKeys")
        || is(crate::names::CUSTOM_MODE, "CustomMode");
    is_zero.then(|| vec![0])
}

impl Model {
    fn new(limits: Limits) -> Self {
        Self {
            variables: Known::new(),
            phase: Phase::Start,
            policies: Vec::new(),
            locks: BTreeSet::new(),
            limits,
        }
    }

    /// The policy for a name: the whole name, then patterns, then the whole GUID.
    fn policy(&self, id: &Id) -> Option<&Policy> {
        let same_guid = || self.policies.iter().filter(|p| p.id.guid == id.guid);
        let text = |name: &[u16]| String::from_utf16_lossy(name);
        let name = text(&id.name);
        let is_pattern_for = |pattern: &str| {
            let digit = |c: char| "0123456789abcdefABCDEF".contains(c);
            pattern.chars().count() == name.chars().count()
                && pattern
                    .chars()
                    .zip(name.chars())
                    .all(|(p, c)| p == c || p == '#' && digit(c))
        };
        same_guid().find(|p| text(&p.id.name) == name).or_else(|| {
            let patterns = same_guid().filter(|p| !p.id.name.is_empty());
            let fitting = patterns.filter(|p| is_pattern_for(&text(&p.id.name)));
            fitting
                .min_by_key(|p| text(&p.id.name).matches('#').count())
                .or_else(|| same_guid().find(|p| p.id.name.is_empty()))
        })
    }

    /// All reasons against a change, and what the variable would be after it.
    fn change(
        &self,
        id: &Id,
        given: u32,
        data: &[u8],
    ) -> (BTreeSet<Refused>, Option<(u32, Vec<u8>)>) {
        use Refused as R;
        let mut wrong = BTreeSet::new();
        let mut add = |condition: bool, reason| {
            if condition {
                wrong.insert(reason);
            }
        };
        let old = self.variables.get(id);
        let is_append = given & APPEND != 0;
        let attributes = given & !APPEND;
        let removes = !is_append && (data.is_empty() || attributes & (BS | RT) == 0);

        // What no variable can have.
        add(attributes & !0xbf != 0, R::Attributes);
        add(attributes & (0x10 | 0x80) != 0, R::SignatureKind);
        add(attributes & AT != 0, R::Signature);
        add(attributes & RT != 0 && attributes & BS == 0, R::Attributes);
        let whole = NV | BS | RT;
        let is_error = attributes & HR != 0 && attributes & (BS | RT) != 0;
        add(is_error && attributes & whole != whole, R::Attributes);
        add(is_append && attributes & (BS | RT) == 0, R::Attributes);

        // Policies and locks have an effect from the end of DXE.
        let policy = self.policy(id).filter(|_| self.phase != Phase::Start);
        let is_locked = policy.is_some_and(|policy| match &policy.lock {
            Lock::Never => false,
            Lock::Always => true,
            Lock::Created => old.is_some(),
            Lock::State(state) => {
                let other = self.variables.get(&state.id);
                let other = other.map(|(_, value)| value.clone());
                other.or_else(|| derived(&state.id)) == Some(vec![state.value])
            }
        });
        let is_locked = is_locked || self.phase != Phase::Start && self.locks.contains(id);
        add(is_locked, R::Locked);

        if self.phase == Phase::Runtime {
            match old {
                Some((a, _)) if a & RT == 0 => {
                    add(true, if removes { R::NotFound } else { R::Hidden });
                }
                Some((a, _)) => add(a & NV == 0, R::RuntimeVolatile),
                None => {
                    let is_kept = attributes & NV != 0 && attributes & RT != 0;
                    add(!removes && !is_kept, R::RuntimeAttributes);
                }
            }
        }
        if removes {
            add(old.is_none(), R::NotFound);
            return (wrong, None);
        }

        add(
            old.is_some_and(|(a, _)| *a != attributes),
            R::OtherAttributes,
        );
        let kept = old
            .filter(|_| is_append)
            .map_or(&[][..], |(_, value)| value);
        let value = [kept, data].concat();
        if let Some(policy) = policy {
            let has_wrong =
                policy.required & !attributes != 0 || policy.forbidden & attributes != 0;
            add(has_wrong, R::PolicyAttributes);
            // Nothing is written without data, so there is no length.
            let max = if policy.max == 0 {
                u32::MAX
            } else {
                policy.max
            };
            let is_long = !(policy.min..=max).contains(&(value.len() as u32));
            add(!data.is_empty() && is_long, R::PolicySize);
        }
        if data.is_empty() {
            // Nothing is added to nothing.
            return (wrong, old.cloned());
        }
        add(
            2 * id.name.len() + 2 + value.len() > 65_460,
            R::VariableSize,
        );

        let is_kept = attributes & NV != 0;
        let others = self.variables.iter().filter(|(other, _)| *other != id);
        let others = others.filter(|(_, (a, _))| (a & NV != 0) == is_kept);
        let (count, bytes) = others
            .fold((1, counted(id, &value)), |(count, bytes), (id, (_, v))| {
                (count + 1, bytes + counted(id, v))
            });
        let limits = &self.limits;
        let (max_count, max_bytes) = match (is_kept, self.phase) {
            (false, _) => (512, 256 << 10),
            (true, Phase::Runtime) => {
                (limits.runtime_count as usize, limits.runtime_bytes as usize)
            }
            (true, _) => (limits.other_count as usize, limits.other_bytes as usize),
        };
        let grows = old.is_none_or(|(_, old)| value.len() > old.len());
        add(
            grows && (count > max_count || bytes > max_bytes),
            R::Capacity,
        );
        (wrong, Some((attributes, value)))
    }

    fn check(&mut self, variables: &mut Variables, id: &Id, attributes: u32, data: &[u8]) -> bool {
        let before = variables.clone();
        let (wrong, new) = self.change(id, attributes, data);
        let result = set(variables, id, attributes, data);
        let context = || {
            format!(
                "{id:?} {attributes:#x} {data:x?} in {:?} with {:?}, policy {:?}",
                self.phase,
                self.variables.get(id),
                self.policy(id)
            )
        };
        match result {
            Ok(()) => {
                assert!(wrong.is_empty(), "accepted {wrong:?}: {}", context());
                match new {
                    Some(new) => self.variables.insert(id.clone(), new),
                    None => self.variables.remove(id),
                };
            }
            Err(why) => {
                assert!(
                    wrong.contains(&why),
                    "{why:?} instead of {wrong:?}: {}",
                    context()
                );
                assert_eq!(
                    *variables,
                    before,
                    "a refused change has an effect: {}",
                    context()
                );
            }
        }
        result.is_ok()
    }

    /// Everything that the guest can read.
    fn compare(&self, variables: &Variables) {
        let is_visible = |a: u32| self.phase != Phase::Runtime || a & RT != 0;
        let visible: Vec<_> = self
            .variables
            .iter()
            .filter(|(_, (a, _))| is_visible(*a))
            .collect();
        for (id, (attributes, value)) in &self.variables {
            match variables.get(id) {
                Ok(found) => {
                    assert!(is_visible(*attributes));
                    assert_eq!((found.attributes, &found.value), (*attributes, value));
                }
                Err(why) => assert!(!is_visible(*attributes) && why == Refused::NotFound),
            }
        }
        let mut found = Vec::new();
        let mut last = None;
        while let Ok(next) = variables.next(last.as_ref()) {
            assert!(last.is_none_or(|last| last < next), "the names have to end");
            found.push(next.clone());
            last = Some(next);
        }
        // Those that nobody has written.
        found.retain(|id| !id.is_reserved());
        let visible: Vec<_> = visible.into_iter().map(|(id, _)| id.clone()).collect();
        assert_eq!(found, visible);

        for (attributes, is_kept) in [(NV | BS | RT, true), (BS | RT, false)] {
            let counts = self
                .variables
                .iter()
                .filter(|(_, (a, _))| (a & NV != 0) == is_kept);
            let used: usize = counts.clone().map(|(id, (_, v))| counted(id, v)).sum();
            let (total, count) = match (is_kept, self.phase) {
                (false, _) => (256 << 10, 512),
                (true, Phase::Runtime) => (self.limits.runtime_bytes, self.limits.runtime_count),
                (true, _) => (self.limits.other_bytes, self.limits.other_count),
            };
            let free = match counts.count() < count as usize {
                true => (total as usize).saturating_sub(used),
                false => 0,
            };
            let room = variables.room(attributes).unwrap();
            assert_eq!((room.total, room.free), (total.into(), free as u64));
        }
    }
}

fn policies() -> Vec<Option<Policy>> {
    let usual = Policy {
        id: id("A1"),
        min: 0,
        max: 0,
        required: 0,
        forbidden: 0,
        lock: Lock::Never,
    };
    let state = |value| {
        Lock::State(Box::new(State {
            id: id("State"),
            value,
        }))
    };
    let setup_mode = Lock::State(Box::new(State {
        id: Id::new(GLOBAL, "SetupMode"),
        value: 1,
    }));
    let mut all = vec![None, Some(usual.clone())];
    for lock in [Lock::Always, Lock::Created, state(7), state(8), setup_mode] {
        all.push(Some(Policy {
            lock,
            ..usual.clone()
        }));
    }
    for (min, max) in [(2, 0), (0, 1), (2, 2)] {
        all.push(Some(Policy {
            min,
            max,
            ..usual.clone()
        }));
    }
    for (required, forbidden) in [(RT, 0), (0, RT), (NV, RT)] {
        all.push(Some(Policy {
            required,
            forbidden,
            ..usual.clone()
        }));
    }
    for name in ["A#", "##", ""] {
        all.push(Some(Policy {
            id: id(name),
            lock: Lock::Always,
            ..usual.clone()
        }));
    }
    all
}

/// Every combination of: the variable before, the phase, a policy, a lock, the attributes and the
/// value.
#[test]
fn every_change_follows_the_rules() {
    let name = id("A1");
    let mut before = vec![None];
    for attributes in [NV | BS, NV | BS | RT, BS, BS | RT, NV | BS | RT | HR] {
        before.extend([&[1][..], &[1, 1]].map(|value| Some((attributes, value.to_vec()))));
    }
    let data: [&[u8]; 4] = [&[], &[1], &[2], &[1, 1]];
    let (mut accepted, mut refused) = (0, 0);
    for old in &before {
        for policy in policies() {
            for has_lock in [false, true] {
                let mut start = Variables::new(empty());
                let mut model = Model::new(Limits::MAX);
                assert!(model.check(&mut start, &id("State"), NV | BS, &[7]));
                if let Some((attributes, value)) = old {
                    assert!(model.check(&mut start, &name, *attributes, value));
                }
                if let Some(policy) = &policy {
                    start.policies().add(policy.clone()).unwrap();
                    model.policies.push(policy.clone());
                }
                if has_lock {
                    start.policies().lock(name.clone()).unwrap();
                    model.locks.insert(name.clone());
                }
                for phase in Phase::ALL {
                    start.set_phase(phase);
                    model.phase = phase;
                    // One bit that UEFI does not know, too.
                    for attributes in (0..=0xff).chain([0x100 | NV | BS]) {
                        for data in data {
                            let (mut variables, mut model) = (start.clone(), model.clone());
                            match model.check(&mut variables, &name, attributes, data) {
                                true => accepted += 1,
                                false => refused += 1,
                            }
                        }
                    }
                    model.compare(&start);
                }
            }
        }
    }
    println!("{accepted} accepted, {refused} refused");
    assert!(accepted > 5_000 && refused > 100_000);
}

/// Long sequences, with limits that are reached quickly.
#[test]
fn sequences_of_changes_follow_the_rules() {
    let mut random = Random(339);
    let names = ["A", "A1", "AF", "Ag", "B", "BB"].map(id);
    let limits = Limits {
        key_bytes: 0,
        other_bytes: 200,
        other_count: 5,
        runtime_bytes: 150,
        runtime_count: 3,
    };
    let usual = [NV | BS, NV | BS | RT, BS, BS | RT];
    let mut results = [0; 2];
    let mut full = 0;
    for _ in 0..600 {
        let mut content = empty();
        content.settings.limits = limits;
        let mut variables = Variables::new(content);
        let mut model = Model::new(limits);
        for _ in 0..80 {
            match random.below(20) {
                0 if model.phase != Phase::Runtime => {
                    let later: Vec<_> = Phase::ALL
                        .into_iter()
                        .filter(|p| *p > model.phase)
                        .collect();
                    model.phase = random.one(&later);
                    variables.set_phase(model.phase);
                }
                1 => {
                    variables.reset();
                    model.phase = Phase::Start;
                    model
                        .variables
                        .retain(|_, (attributes, _)| *attributes & NV != 0);
                    model.policies.clear();
                    model.locks.clear();
                }
                2 => {
                    let mut policy = random.one(&policies()[1..]).unwrap();
                    policy.id = random.one(&["A", "A1", "A#", "#1", "##", "B#", "#", ""].map(id));
                    let is_known = model.policies.iter().any(|p| p.id == policy.id);
                    let expected = match (model.phase, is_known) {
                        (Phase::Start, false) => Ok(()),
                        (Phase::Start, true) => Err(Refused::PolicyExists),
                        _ => Err(Refused::PoliciesClosed),
                    };
                    assert_eq!(variables.policies().add(policy.clone()), expected);
                    if expected.is_ok() {
                        model.policies.push(policy);
                    }
                }
                3 => {
                    let name = random.one(&names);
                    let expected = match model.phase {
                        Phase::Start => Ok(()),
                        _ => Err(Refused::LocksClosed),
                    };
                    assert_eq!(variables.policies().lock(name.clone()), expected);
                    if expected.is_ok() {
                        model.locks.insert(name);
                    }
                }
                _ => {
                    let name = random.one(&names);
                    let mut attributes = match model.variables.get(&name) {
                        Some((attributes, _)) if random.below(4) > 0 => *attributes,
                        _ => random.one(&usual),
                    };
                    if random.below(4) == 0 {
                        attributes |= APPEND;
                    }
                    let mut data = vec![0; random.one(&[0, 1, 1, 2, 10, 30, 70])];
                    data.fill_with(|| random.below(2) as u8);
                    let (wrong, _) = model.change(&name, attributes, &data);
                    full += usize::from(wrong.contains(&Refused::Capacity));
                    let is_done = model.check(&mut variables, &name, attributes, &data);
                    results[usize::from(is_done)] += 1;
                }
            }
            model.compare(&variables);
        }
    }
    println!("{results:?}, {full} without room");
    assert!(results.iter().all(|count| *count > 5_000) && full > 1_000);
}

/// Every name of 07-variable-interface.md (5), and names that only look like them.
#[test]
fn names_with_a_meaning_cannot_be_written() {
    let guid = |text: &str| {
        let digits: Vec<u8> = text.bytes().filter(|c| *c != b'-').collect();
        let byte = |i: usize| {
            u8::from_str_radix(std::str::from_utf8(&digits[2 * i..2 * i + 2]).unwrap(), 16).unwrap()
        };
        // The first three numbers have their lowest byte first.
        [3, 2, 1, 0, 5, 4, 7, 6, 8, 9, 10, 11, 12, 13, 14, 15].map(byte)
    };
    let global = guid("8BE4DF61-93CA-11D2-AA0D-00E098032B8C");
    let security = guid("D719B2CB-3D3A-4596-A3BC-DAD00E67656F");
    let certificates = guid("D9BEE56E-75DC-49D9-B4D7-B534210F637A");
    let reserved = [
        (global, "SetupMode"),
        (global, "SecureBoot"),
        (global, "SignatureSupport"),
        (global, "VendorKeys"),
        (global, "AuditMode"),
        (global, "DeployedMode"),
        (global, "VendorKeysNv"),
        (
            guid("F0A30BC7-AF08-4556-99C4-001009C93A44"),
            "SecureBootEnable",
        ),
        (guid("C076EC0C-7028-4399-A072-71EE5C448B9F"), "CustomMode"),
        (guid("9073E4E0-60EC-4B6E-9903-4C223C260F3C"), "VendorKeysNv"),
        (certificates, "certdb"),
        (certificates, "certdbv"),
    ];
    let signed = [
        (global, "PK"),
        (global, "KEK"),
        (security, "db"),
        (security, "dbx"),
        (security, "dbt"),
        (security, "dbr"),
        (security, "anything"),
    ];
    let usual = NV | BS | RT;
    let all = [
        0,
        usual,
        usual | APPEND,
        usual | AT,
        usual | AT | APPEND,
        BS,
        0x100,
        0x80,
    ];
    let mut variables = Variables::new(empty());
    let before = variables.clone();
    for phase in Phase::ALL {
        variables.set_phase(phase);
        for (names, expected) in [
            (&reserved[..], Refused::Reserved),
            (&signed[..], Refused::Signature),
        ] {
            for (guid, name) in names {
                for attributes in all {
                    for data in [&[][..], &[1]] {
                        let result = set(&mut variables, &Id::new(*guid, name), attributes, data);
                        assert_eq!(result, Err(expected), "{name} {attributes:#x}");
                    }
                }
            }
        }
    }
    variables.reset();
    assert_eq!(variables, before);
    // The names are compared exactly, and with their GUID.
    for id in [
        Id::new(global, "setupmode"),
        Id::new(global, "SetupMode2"),
        Id::new(global, "certdb"),
        Id::new(global, "db"),
        Id::new(certificates, "certdbx"),
        id("SecureBoot"),
        id("PK"),
    ] {
        set(&mut variables, &id, usual, &[1]).unwrap();
    }
}

fn read(variables: &Variables, guid: [u8; 16], name: &str) -> Option<(u32, Vec<u8>)> {
    let found = variables.get(&Id::new(guid, name)).ok()?;
    Some((found.attributes, found.value))
}

#[test]
fn variables_of_the_state_have_known_values() {
    use crate::names::{CUSTOM_MODE, SECURE_BOOT_ENABLE};
    let with_owner = |has_owner: bool, secure_boot: bool| {
        let mut content = empty();
        content.settings.secure_boot = secure_boot;
        if has_owner {
            content.variables.push(Variable {
                guid: GLOBAL,
                name: "PK".encode_utf16().collect(),
                attributes: NV | BS | RT | AT,
                value: vec![1],
                time: None,
                signer: None,
            });
        }
        content
    };
    for (has_owner, setting) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut variables = Variables::new(with_owner(has_owner, setting));
        let flag = |value: bool| vec![u8::from(value)];
        let is_active = has_owner && setting;
        let global = |variables: &Variables, name| read(variables, GLOBAL, name);
        for phase in Phase::ALL {
            variables.set_phase(phase);
            let setup = Some((BS | RT, flag(!has_owner)));
            assert_eq!(global(&variables, "SetupMode"), setup);
            let active = Some((BS | RT, flag(is_active)));
            assert_eq!(global(&variables, "SecureBoot"), active);
            assert_eq!(global(&variables, "VendorKeys"), Some((BS | RT, vec![0])));
            let (_, kinds) = global(&variables, "SignatureSupport").unwrap();
            assert_eq!(kinds.len(), 5 * 16);
            for name in ["AuditMode", "DeployedMode", "VendorKeysNv"] {
                assert_eq!(global(&variables, name), None);
            }
            let is_firmware = phase != Phase::Runtime;
            let mode = read(&variables, CUSTOM_MODE, "CustomMode");
            assert_eq!(mode, is_firmware.then(|| (NV | BS, vec![0])));
            let enable = read(&variables, SECURE_BOOT_ENABLE, "SecureBootEnable");
            let expected = (is_firmware && has_owner).then(|| (NV | BS, flag(setting)));
            assert_eq!(enable, expected);
        }
        // A new owner counts at once, but Secure Boot only after a reset.
        variables.replace(with_owner(!has_owner, setting));
        variables.reset_phase_only();
        assert_eq!(
            global(&variables, "SetupMode"),
            Some((BS | RT, flag(has_owner)))
        );
        assert_eq!(
            global(&variables, "SecureBoot"),
            Some((BS | RT, flag(is_active)))
        );
        variables.reset();
        let active = flag(!has_owner && setting);
        assert_eq!(global(&variables, "SecureBoot"), Some((BS | RT, active)));
    }
}

/// The limits for what gets lost without power, and for one variable.
#[test]
fn volatile_variables_have_limits_of_their_own() {
    let mut variables = Variables::new(empty());
    for i in 0..MAX_VOLATILE_COUNT {
        set(&mut variables, &id(&format!("{i:04}")), BS, &[1]).unwrap();
    }
    let full = set(&mut variables, &id("more"), BS, &[1]);
    assert_eq!(full, Err(Refused::Capacity));
    assert_eq!(variables.room(BS).unwrap().free, 0);
    set(&mut variables, &id("more"), NV | BS, &[1]).unwrap();
    // Not more, or less.
    set(&mut variables, &id("0000"), BS, &[2]).unwrap();
    set(&mut variables, &id("0000"), BS, &[]).unwrap();
    set(&mut variables, &id("other"), BS, &[1]).unwrap();

    let mut variables = Variables::new(empty());
    let longest = 65_460 - 2 * 2;
    for name in ["a", "b", "c", "d"] {
        let long = set(&mut variables, &id(name), BS, &vec![1; longest + 1]);
        assert_eq!(long, Err(Refused::VariableSize));
        set(&mut variables, &id(name), BS, &vec![1; longest]).unwrap();
        let long = set(&mut variables, &id(name), BS | APPEND, &[1]);
        assert_eq!(long, Err(Refused::VariableSize));
    }
    let free = variables.room(BS).unwrap().free as usize;
    let rest = free - counted(&id("e"), &[]);
    let used = MAX_VOLATILE_BYTES - free;
    assert_eq!(used, 4 * counted(&id("a"), &vec![0; longest]));
    let result = set(&mut variables, &id("e"), BS, &vec![1; rest + 1]);
    assert_eq!(result, Err(Refused::Capacity));
    set(&mut variables, &id("e"), BS, &vec![1; rest]).unwrap();
    assert_eq!(variables.room(BS).unwrap().free, 0);
    let result = set(&mut variables, &id("e"), BS | APPEND, &[1]);
    assert_eq!(result, Err(Refused::Capacity));
}

/// The operating system cannot use the room of the firmware, but can still change and remove.
#[test]
fn the_firmware_has_room_that_a_guest_cannot_use_up() {
    let limits = Limits::MAX;
    let mut variables = Variables::new(empty());
    variables.set_phase(Phase::Runtime);
    let all = NV | BS | RT;
    for i in 0..limits.runtime_count {
        set(&mut variables, &id(&format!("{i:04}")), all, &[1]).unwrap();
    }
    let new = id("new");
    assert_eq!(set(&mut variables, &new, all, &[1]), Err(Refused::Capacity));
    assert_eq!(variables.room(all).unwrap().free, 0);
    variables.reset();
    for i in limits.runtime_count..limits.other_count {
        set(&mut variables, &id(&format!("{i:04}")), all, &[1]).unwrap();
    }
    assert_eq!(set(&mut variables, &new, all, &[1]), Err(Refused::Capacity));
    variables.set_phase(Phase::Runtime);
    set(&mut variables, &id("0000"), all, &[2]).unwrap();
    set(&mut variables, &id("0000"), all, &[]).unwrap();
    // Still more than it can have.
    assert_eq!(set(&mut variables, &new, all, &[1]), Err(Refused::Capacity));
}

/// The form of the variables that UEFI 1.10 defines.
#[test]
fn standard_variables_have_their_attributes_and_form() {
    let all = NV | BS | RT;
    let option = |paths: u16, rest: &[u8]| {
        let start = [&1_u32.to_le_bytes()[..], &paths.to_le_bytes()].concat();
        [&start, rest].concat()
    };
    let text = [b'a', 0, 0, 0];
    let good = [
        ("BootOrder", all, vec![1, 0, 2, 0]),
        ("DriverOrder", all, vec![1, 0]),
        ("BootNext", all, vec![1, 0]),
        ("Timeout", all, vec![5, 0]),
        ("BootCurrent", BS | RT, vec![1, 0]),
        ("Lang", all, b"eng".to_vec()),
        ("LangCodes", BS | RT, b"eng".to_vec()),
        ("ConIn", all, vec![1]),
        ("ConOut", all, vec![1]),
        ("ErrOut", all, vec![1]),
        ("ConInDev", BS | RT, vec![1]),
        ("ConOutDev", BS | RT, vec![1]),
        ("ErrOutDev", BS | RT, vec![1]),
        ("Boot0000", all, option(0, &text)),
        (
            "BootaBcF",
            all,
            option(3, &[&text[..], &[1, 2, 3]].concat()),
        ),
        (
            "Driver0001",
            all,
            option(1, &[&text[..], &[1, 2, 3]].concat()),
        ),
        // Later versions of UEFI may define these. Nothing is known about them here.
        ("SysPrep0000", BS, vec![1]),
        ("Boot000G", BS, vec![1]),
        ("Boot00000", BS, vec![1]),
    ];
    for (name, attributes, value) in &good {
        let id = Id::new(GLOBAL, name);
        let mut variables = Variables::new(empty());
        let is_known = !["SysPrep0000", "Boot000G", "Boot00000"].contains(name);
        for other in [NV | BS, all, BS, BS | RT] {
            let result = set(&mut variables, &id, other, value);
            match other == *attributes || !is_known {
                true => assert_eq!(result, Ok(()), "{name} {other:#x}"),
                false => assert_eq!(result, Err(Refused::Standard), "{name} {other:#x}"),
            }
            let _ = set(&mut variables, &id, other, &[]);
        }
        // The same name of somebody else is not defined.
        set(&mut variables, &super::rules::id(name), NV | BS, &[1]).unwrap();
    }
    let bad = [
        ("BootOrder", vec![1]),
        ("DriverOrder", vec![1, 0, 2]),
        ("BootNext", vec![1]),
        ("BootNext", vec![1, 0, 0]),
        ("Timeout", vec![1, 0, 0, 0]),
        ("Boot0000", vec![1]),
        ("Boot0000", option(0, &[])),
        ("Boot0000", option(0, b"a\0")),
        ("Boot0000", option(1, &text)),
        ("Boot0000", option(4, &[&text[..], &[1, 2, 3]].concat())),
        ("Driver0000", option(u16::MAX, &text)),
        // The zero is in the middle of two characters.
        ("Boot0000", option(0, &[1, 0, 0, 1])),
    ];
    for (name, value) in bad {
        let mut variables = Variables::new(empty());
        let result = set(&mut variables, &Id::new(GLOBAL, name), all, &value);
        assert_eq!(result, Err(Refused::Standard), "{name} {value:?}");
    }
    // What is checked is the result.
    let mut variables = Variables::new(empty());
    let order = Id::new(GLOBAL, "BootOrder");
    set(&mut variables, &order, all, &[1, 0]).unwrap();
    let result = set(&mut variables, &order, all | APPEND, &[1]);
    assert_eq!(result, Err(Refused::Standard));
    set(&mut variables, &order, all | APPEND, &[2, 0]).unwrap();
    assert_eq!(
        read(&variables, GLOBAL, "BootOrder").unwrap().1,
        [1, 0, 2, 0]
    );
}

/// A lock that depends on another variable has an effect exactly if the guest reads this value there. A
/// lock that was accepted, but never has an effect, would only look like protection.
#[test]
fn locks_look_at_the_values_that_the_guest_reads() {
    use crate::names::{CUSTOM_MODE, SECURE_BOOT_ENABLE};
    let with_owner = |secure_boot| {
        let mut content = empty();
        content.settings.secure_boot = secure_boot;
        content.variables.push(Variable {
            guid: GLOBAL,
            name: "PK".encode_utf16().collect(),
            attributes: NV | BS | RT | AT,
            value: vec![1],
            time: None,
            signer: None,
        });
        content
    };
    let conditions = [
        Id::new(GLOBAL, "SetupMode"),
        Id::new(GLOBAL, "SecureBoot"),
        Id::new(GLOBAL, "VendorKeys"),
        Id::new(GLOBAL, "SignatureSupport"),
        // It never exists.
        Id::new(GLOBAL, "AuditMode"),
        Id::new(CUSTOM_MODE, "CustomMode"),
        Id::new(SECURE_BOOT_ENABLE, "SecureBootEnable"),
        id("Missing"),
        id("One"),
        id("Two"),
        id("TwoSame"),
        id("Volatile"),
    ];
    let mut locked = BTreeSet::new();
    for content in [empty(), with_owner(false), with_owner(true)] {
        for condition in &conditions {
            for value in [0, 1, 7, 0x26] {
                let mut variables = Variables::new(content.clone());
                for (name, attributes, value) in [
                    ("One", NV | BS, &[7][..]),
                    ("Two", NV | BS | RT, &[7, 0]),
                    ("TwoSame", BS, &[7, 7]),
                    ("Volatile", BS, &[1]),
                ] {
                    set(&mut variables, &id(name), attributes, value).unwrap();
                }
                let policy = Policy {
                    id: id("A1"),
                    min: 0,
                    max: 0,
                    required: 0,
                    forbidden: 0,
                    lock: Lock::State(Box::new(State {
                        id: condition.clone(),
                        value,
                    })),
                };
                variables.policies().add(policy).unwrap();
                let read = variables.get(condition).map(|found| found.value);
                let expected = match read == Ok(vec![value]) {
                    true => Err(Refused::Locked),
                    false => Ok(()),
                };
                // The operating system does not see all of them, but its start does not end a lock.
                for phase in [Phase::EndOfDxe, Phase::ReadyToBoot, Phase::Runtime] {
                    variables.set_phase(phase);
                    let mut variables = variables.clone();
                    let result = set(&mut variables, &id("A1"), NV | BS | RT, &[1]);
                    assert_eq!(result, expected, "{condition:?} {value} {phase:?}");
                }
                if expected.is_err() {
                    locked.insert((condition.clone(), value));
                }
            }
        }
    }
    let found = |guid, name, value| locked.contains(&(Id::new(guid, name), value));
    for value in [0, 1] {
        assert!(found(GLOBAL, "SetupMode", value));
        assert!(found(GLOBAL, "SecureBoot", value));
        assert!(found(SECURE_BOOT_ENABLE, "SecureBootEnable", value));
    }
    assert!(found(GLOBAL, "VendorKeys", 0) && found(CUSTOM_MODE, "CustomMode", 0));
    assert!(found(VENDOR, "One", 7) && found(VENDOR, "Volatile", 1));
    assert_eq!(locked.len(), 10);
}

/// The most exact policy counts, and a lock counts whatever the policies say.
#[test]
fn one_policy_counts_and_locks_always_do() {
    let free = Policy {
        id: id("A1"),
        min: 0,
        max: 0,
        required: 0,
        forbidden: 0,
        lock: Lock::Never,
    };
    let locked = |name| Policy {
        id: id(name),
        lock: Lock::Always,
        ..free.clone()
    };
    let write = |policies: &[Policy], lock: Option<&str>| {
        let mut variables = Variables::new(empty());
        for policy in policies {
            variables.policies().add(policy.clone()).unwrap();
        }
        if let Some(name) = lock {
            // Again, which must not look like an error.
            variables.policies().lock(id(name)).unwrap();
            variables.policies().lock(id(name)).unwrap();
        }
        variables.set_phase(Phase::EndOfDxe);
        set(&mut variables, &id("A1"), NV | BS, &[1])
    };
    for others in [vec!["A#"], vec!["##", "A#"], vec![""], vec!["", "##"]] {
        let mut policies: Vec<_> = others.into_iter().map(locked).collect();
        assert_eq!(write(&policies, None), Err(Refused::Locked));
        policies.push(free.clone());
        assert_eq!(write(&policies, None), Ok(()));
        assert_eq!(write(&policies, Some("A1")), Err(Refused::Locked));
        assert_eq!(write(&policies, Some("A2")), Ok(()));
    }
    let pattern = Policy {
        id: id("A#"),
        ..free.clone()
    };
    assert_eq!(write(&[locked("##"), pattern.clone()], None), Ok(()));
    assert_eq!(write(&[pattern, locked("##")], None), Ok(()));
}

#[test]
fn policies_and_locks_have_limits_together() {
    use crate::names::MAX_NAME;
    use crate::policy::MAX_COUNT;
    let policy = |name: &str| Policy {
        id: id(name),
        min: 0,
        max: 0,
        required: 0,
        forbidden: 0,
        lock: Lock::Never,
    };
    let mut variables = Variables::new(empty());
    let policies = variables.policies();
    for i in 0..MAX_COUNT / 2 {
        policies.add(policy(&format!("{i:04}"))).unwrap();
        policies.lock(id(&format!("{i:04}"))).unwrap();
    }
    assert_eq!(policies.add(policy("more")), Err(Refused::PolicyCapacity));
    assert_eq!(policies.lock(id("more")), Err(Refused::PolicyCapacity));
    // It is there already, so nothing is added.
    assert_eq!(policies.lock(id("0000")), Ok(()));
    assert_eq!(policies.add(policy("0000")), Err(Refused::PolicyExists));

    let mut variables = Variables::new(empty());
    let policies = variables.policies();
    let long = |len| id(&"x".repeat(len));
    policies.lock(long(MAX_NAME)).unwrap();
    // Each has 20 bytes for the GUID and the length of the name. 60 of the 64 KiB are left.
    assert_eq!(policies.lock(long(21)), Err(Refused::PolicyCapacity));
    policies.lock(long(20)).unwrap();
    assert_eq!(policies.lock(id("x")), Err(Refused::PolicyCapacity));
}
