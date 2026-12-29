//! The variables while the VM runs, and what the guest can do with them.
//!
//! Nothing here uses a file or a socket. A change that has to be stored is only calculated, and
//! [`Variables::replace`] makes it later, so that a failure leaves everything as it was.

use tivisor_common::codec::{Error, Item, LIST_MIN_LEN, Reader, read_list, write_list};
use tivisor_common::record;
use tivisor_common::variables::Phase;

use crate::content::{Content, Limits, MAX_VARIABLE, Variable};
use crate::names::{CUSTOM_MODE, GLOBAL, Id, SECURE_BOOT_ENABLE};
use crate::policy::{Policies, Policy};
use crate::results::Refused;
use crate::standard;

/// The limits for variables that get lost without power.
pub(crate) const MAX_VOLATILE_BYTES: usize = 256 << 10;
pub(crate) const MAX_VOLATILE_COUNT: usize = 512;

const NON_VOLATILE: u32 = Variable::NON_VOLATILE;
const BOOT: u32 = Variable::BOOT_SERVICE_ACCESS;
const RUNTIME: u32 = Variable::RUNTIME_ACCESS;
const ERROR_RECORD: u32 = Variable::HARDWARE_ERROR_RECORD;
const SIGNED: u32 = Variable::TIME_BASED_AUTHENTICATED;
/// Not an attribute of the variable: the value is added to the one that is there.
const APPEND: u32 = 0x40;
/// Signatures with a counter, which UEFI has given up, and those of a later version.
const OTHER_SIGNATURES: u32 = 0x10 | 0x80;

impl Variable {
    pub(crate) fn id(&self) -> Id {
        Id {
            guid: self.guid,
            name: self.name.clone(),
        }
    }

    fn has(&self, attribute: u32) -> bool {
        self.attributes & attribute != 0
    }

    /// The operating system sees less than the firmware.
    fn is_visible(&self, phase: Phase) -> bool {
        phase != Phase::Runtime || self.has(RUNTIME)
    }

    /// Changes need a signature.
    fn is_signed(&self) -> bool {
        self.has(SIGNED)
            || self.time.is_some()
            || self.signer.is_some()
            || self.id().is_always_signed()
    }

    /// Whether [`Variables::set`] accepts these attributes and this value, as far as they do not depend
    /// on anything else. Without [`BOOT`] it removes the variable, so none can exist without.
    fn has_possible_form(&self) -> bool {
        self.has(BOOT)
            && check_attributes(self.attributes).is_ok()
            && standard::is_possible(&self.id(), self.attributes, &self.value)
    }
}

/// Whether this version can use a store or saved data with these variables.
///
/// **This is the only place that refuses variables with signatures** (#342 removes it): nothing checks
/// the form of keys yet, and Secure Boot must not be shown as active with keys that nobody has checked.
pub(crate) fn check_supported(content: &Content) -> Result<(), &'static str> {
    match content.variables.iter().any(Variable::is_signed) {
        true => Err("there are keys or other signed variables, which this version cannot use yet"),
        false => Ok(()),
    }
}

/// Whether the guest or an administrator could have stored these. The file format does not know about
/// the names that only this process makes.
pub(crate) fn check_names(content: &Content) -> Result<(), &'static str> {
    match content.variables.iter().any(|v| v.id().is_reserved()) {
        true => Err("there is a variable that can never be stored"),
        false => Ok(()),
    }
}

/// Whether the guest could have written these attributes and values.
///
/// **A stricter check refuses stores that were written before it** (6.1).
pub(crate) fn check_form(content: &Content) -> Result<(), &'static str> {
    match content.variables.iter().all(Variable::has_possible_form) {
        true => Ok(()),
        false => Err("there is a variable with attributes or a value that UEFI does not allow"),
    }
}

/// All variables, and everything else that decides what the guest can do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Variables {
    /// What is in the store.
    content: Content,
    volatile: Volatile,
    phase: Phase,
    policies: Policies,
    /// `SecureBoot`, which stays the same until the next reset.
    secure_boot: bool,
}

/// Variables that get lost with the next reset. Ordered as those in the store.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Volatile(Vec<Variable>);

/// One of them in saved data.
struct SavedVolatile(Variable);

impl Item<Error> for SavedVolatile {
    const MIN_LEN: usize = 16 + LIST_MIN_LEN + 4 + LIST_MIN_LEN;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        let Variable {
            guid,
            name,
            attributes,
            value,
            time: _,
            signer: _,
        } = &self.0;
        Item::<Error>::write(guid, out)?;
        write_list::<_, Error>(name, MAX_VARIABLE / 2, out)?;
        Item::<Error>::write(attributes, out)?;
        write_list::<_, Error>(value, MAX_VARIABLE, out)
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, Error> {
        Ok(Self(Variable {
            guid: Item::<Error>::read(input)?,
            name: read_list::<_, Error>(input, MAX_VARIABLE / 2)?,
            attributes: Item::<Error>::read(input)?,
            value: read_list::<_, Error>(input, MAX_VARIABLE)?,
            time: None,
            signer: None,
        }))
    }
}

impl Item<Error> for Volatile {
    const MIN_LEN: usize = LIST_MIN_LEN;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        self.check()?;
        let items: Vec<_> = self.0.iter().cloned().map(SavedVolatile).collect();
        write_list::<_, Error>(&items, MAX_VOLATILE_COUNT, out)
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, Error> {
        let items = read_list::<_, Error>(input, MAX_VOLATILE_COUNT)?;
        let volatile = Self(items.into_iter().map(|SavedVolatile(v)| v).collect());
        volatile.check()?;
        Ok(volatile)
    }
}

impl Volatile {
    /// The guest could have made them.
    fn check(&self) -> Result<(), &'static str> {
        if !self.0.is_sorted_by(|a, b| a.id() < b.id()) {
            return Err("volatile variables in the wrong order");
        }
        let is_possible = |variable: &Variable| {
            let id = variable.id();
            let is_name = !id.name.is_empty() && !id.name.contains(&0) && !id.is_reserved();
            let has_access = matches!(variable.attributes, a if a == BOOT || a == BOOT | RUNTIME);
            let len = 2 * (id.name.len() + 1) + variable.value.len();
            let fits = !variable.value.is_empty() && len <= MAX_VARIABLE;
            let has_form = has_access && variable.has_possible_form();
            is_name && has_form && fits && !variable.is_signed()
        };
        if !self.0.iter().all(is_possible) {
            return Err("a volatile variable that is not possible");
        }
        let (count, bytes) = used(&self.0, |_| true);
        match count <= MAX_VOLATILE_COUNT && bytes <= MAX_VOLATILE_BYTES {
            true => Ok(()),
            false => Err("too many volatile variables"),
        }
    }
}

record!(Error; Changing {
    phase: Phase,
    secure_boot: bool,
    policies: Policies,
    volatile: Volatile,
});
/// Everything except for the content of the store, for saved data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Changing {
    phase: Phase,
    secure_boot: bool,
    policies: Policies,
    volatile: Volatile,
}

fn used(variables: &[Variable], counts: impl Fn(&&Variable) -> bool) -> (usize, usize) {
    let counted = variables.iter().filter(counts);
    counted.fold((0, 0), |(count, bytes), variable| {
        (count + 1, bytes + variable.stored_len())
    })
}

/// What a change of the guest needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Change {
    /// It was made, or there was nothing to change.
    Done,
    /// This content has to be stored first. Then [`Variables::replace`] makes the change.
    Store(Content),
}

/// How much room there is for variables with some attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Room {
    pub(crate) total: u64,
    pub(crate) free: u64,
}

impl Variables {
    /// Those of a guest that begins.
    pub(crate) fn new(content: Content) -> Self {
        let mut variables = Self {
            content,
            volatile: Volatile::default(),
            phase: Phase::Start,
            policies: Policies::default(),
            secure_boot: false,
        };
        variables.reset();
        variables
    }

    /// Those of a saved VM. Both parts are correct, but may not fit to each other.
    pub(crate) fn restored(content: Content, changing: Changing) -> Result<Self, &'static str> {
        let Changing {
            phase,
            secure_boot,
            policies,
            volatile,
        } = changing;
        let is_stored = |variable: &Variable| find(&content.variables, &variable.id()).is_ok();
        if volatile.0.iter().any(is_stored) {
            return Err("a variable exists twice");
        }
        // The guest would believe that something was verified.
        if secure_boot && !content.settings.secure_boot {
            return Err("Secure Boot is active against the settings");
        }
        if phase >= Phase::EndOfDxe && !policies.is_closed() {
            return Err("policies can still be added after the end of DXE");
        }
        Ok(Self {
            content,
            volatile,
            phase,
            policies,
            secure_boot,
        })
    }

    pub(crate) fn changing(&self) -> Changing {
        Changing {
            phase: self.phase,
            secure_boot: self.secure_boot,
            policies: self.policies.clone(),
            volatile: self.volatile.clone(),
        }
    }

    pub(crate) fn phase(&self) -> Phase {
        self.phase
    }

    pub(crate) fn content(&self) -> &Content {
        &self.content
    }

    /// The change was stored.
    pub(crate) fn replace(&mut self, content: Content) {
        self.content = content;
    }

    /// The guest begins again.
    pub(crate) fn reset(&mut self) {
        self.phase = Phase::Start;
        self.volatile = Volatile::default();
        self.policies = Policies::default();
        self.secure_boot = self.has_owner() && self.content.settings.secure_boot;
    }

    /// For what a guest sees while the firmware runs, without the rest of a reset.
    #[cfg(test)]
    pub(crate) fn reset_phase_only(&mut self) {
        self.phase = Phase::Start;
    }

    /// The caller knows that it is a later one. Leaving some out changes nothing: whatever one of them
    /// forbids is forbidden in all later ones too.
    pub(crate) fn set_phase(&mut self, phase: Phase) {
        self.phase = phase;
        if phase >= Phase::EndOfDxe {
            self.policies.close();
        }
    }

    pub(crate) fn policies(&mut self) -> &mut Policies {
        &mut self.policies
    }

    fn has_owner(&self) -> bool {
        find(&self.content.variables, &Id::new(GLOBAL, "PK")).is_ok()
    }

    /// Those that this process makes from its state. They are nowhere else, so nobody can change them.
    fn derived(&self) -> Vec<Variable> {
        /// The ways to name a signature or what is signed: SHA-256, SHA-384, SHA-512, RSA-2048 and
        /// X.509.
        const SIGNATURES: [[u8; 16]; 5] = [
            [
                0x26, 0x16, 0xc4, 0xc1, 0x4c, 0x50, 0x92, 0x40, 0xac, 0xa9, 0x41, 0xf9, 0x36, 0x93,
                0x43, 0x28,
            ],
            [
                0x07, 0x53, 0x3e, 0xff, 0xd0, 0x9f, 0xc9, 0x48, 0x85, 0xf1, 0x8a, 0xd5, 0x6c, 0x70,
                0x1e, 0x01,
            ],
            [
                0xae, 0x0f, 0x3e, 0x09, 0xc4, 0xa6, 0x50, 0x4f, 0x9f, 0x1b, 0xd4, 0x1e, 0x2b, 0x89,
                0xc1, 0x9a,
            ],
            [
                0xe8, 0x66, 0x57, 0x3c, 0x9c, 0x26, 0x34, 0x4e, 0xaa, 0x14, 0xed, 0x77, 0x6e, 0x85,
                0xb3, 0xb6,
            ],
            [
                0xa1, 0x59, 0xc0, 0xa5, 0xe4, 0x94, 0xa7, 0x4a, 0x87, 0xb5, 0xab, 0x15, 0x5c, 0x2b,
                0xf0, 0x72,
            ],
        ];
        let make = |guid, name, attributes, value| Variable {
            guid,
            name: str::encode_utf16(name).collect(),
            attributes,
            value,
            time: None,
            signer: None,
        };
        let flag = |value: bool| vec![u8::from(value)];
        let all = BOOT | RUNTIME;
        let kept = NON_VOLATILE | BOOT;
        let has_owner = self.has_owner();
        let mut derived = vec![
            make(GLOBAL, "SetupMode", all, flag(!has_owner)),
            make(GLOBAL, "SecureBoot", all, flag(self.secure_boot)),
            make(GLOBAL, "SignatureSupport", all, SIGNATURES.concat()),
            make(GLOBAL, "VendorKeys", all, flag(false)),
            make(CUSTOM_MODE, "CustomMode", kept, flag(false)),
        ];
        if has_owner {
            let value = flag(self.content.settings.secure_boot);
            derived.push(make(SECURE_BOOT_ENABLE, "SecureBootEnable", kept, value));
        }
        derived
    }

    /// One of those that the guest can write, whether it can see it now or not.
    fn stored(&self, id: &Id) -> Option<&Variable> {
        let lists = [&self.content.variables, &self.volatile.0];
        let mut found = lists
            .iter()
            .filter_map(|list| Some(&list[find(list, id).ok()?]));
        found.next()
    }

    /// Any variable, whether the guest can see it now or not.
    fn find(&self, id: &Id) -> Option<Variable> {
        let derived = self.derived().into_iter().find(|v| v.id() == *id);
        derived.or_else(|| self.stored(id).cloned())
    }

    pub(crate) fn get(&self, id: &Id) -> Result<Variable, Refused> {
        let found = self.find(id);
        let visible = found.filter(|variable| variable.is_visible(self.phase));
        visible.ok_or(Refused::NotFound)
    }

    /// The first variable, or the one after another one.
    pub(crate) fn next(&self, after: Option<&Id>) -> Result<Id, Refused> {
        if let Some(id) = after {
            self.get(id).map_err(|_| Refused::Previous)?;
        }
        let derived = self.derived();
        let all = derived.iter().chain(&self.content.variables);
        let visible = all
            .chain(&self.volatile.0)
            .filter(|variable| variable.is_visible(self.phase));
        let later = visible.filter(|variable| {
            after.is_none_or(|id| (variable.guid, &variable.name) > (id.guid, &id.name))
        });
        let next = later.min_by(|a, b| (a.guid, &a.name).cmp(&(b.guid, &b.name)));
        next.map(Variable::id).ok_or(Refused::NotFound)
    }

    pub(crate) fn room(&self, attributes: u32) -> Result<Room, Refused> {
        let attributes = attributes & !APPEND;
        check_attributes(attributes)?;
        let is_runtime = self.phase == Phase::Runtime;
        if attributes & BOOT == 0 || is_runtime && attributes & RUNTIME == 0 {
            return Err(Refused::Attributes);
        }
        let ((count, bytes), limit) = match attributes & NON_VOLATILE {
            0 => (used(&self.volatile.0, |_| true), VOLATILE),
            _ => (used(&self.content.variables, |v| !v.is_key()), self.limit()),
        };
        let free = match count < limit.count {
            true => limit.bytes.saturating_sub(bytes),
            false => 0,
        };
        Ok(Room {
            total: limit.bytes as u64,
            free: free as u64,
        })
    }

    /// For all stored variables except for the keys. Some room is only for the firmware, or a guest
    /// that has used up everything could not start again.
    fn limit(&self) -> Limit {
        let Limits {
            key_bytes: _,
            other_bytes,
            other_count,
            runtime_bytes,
            runtime_count,
        } = self.content.settings.limits;
        let (bytes, count) = match self.phase {
            Phase::Runtime => (runtime_bytes, runtime_count),
            _ => (other_bytes, other_count),
        };
        Limit {
            bytes: bytes as usize,
            count: count as usize,
        }
    }

    /// Creates, changes or removes a variable, or adds something to its value. After an error, nothing
    /// is different.
    pub(crate) fn set(&mut self, id: &Id, attributes: u32, data: &[u8]) -> Result<Change, Refused> {
        let is_append = attributes & APPEND != 0;
        let attributes = attributes & !APPEND;
        let existing = self.stored(id);

        // Before everything that could remove or change a variable.
        if id.is_reserved() {
            return Err(Refused::Reserved);
        }
        if id.is_always_signed() || existing.is_some_and(Variable::is_signed) {
            return Err(Refused::Signature);
        }
        check_attributes(attributes)?;
        if attributes & SIGNED != 0 {
            return Err(Refused::Signature);
        }
        let has_access = attributes & (BOOT | RUNTIME) != 0;
        if is_append && !has_access {
            return Err(Refused::Attributes);
        }
        let removes = !is_append && (data.is_empty() || !has_access);

        // The firmware has registered them for what comes after the end of DXE.
        let counts = self.phase >= Phase::EndOfDxe;
        // Also of those that only the firmware can see. Otherwise the start of the operating system would
        // end a lock.
        let value = |id: &Id| self.find(id).map(|variable| variable.value);
        if counts && self.policies.is_locked(id, value) {
            return Err(Refused::Locked);
        }
        let policy = self.policies.find(id).filter(|_| counts);

        if self.phase == Phase::Runtime {
            let is_stored = attributes & NON_VOLATILE != 0 && attributes & RUNTIME != 0;
            match existing {
                Some(variable) if !variable.is_visible(self.phase) => {
                    return Err(match removes {
                        true => Refused::NotFound,
                        false => Refused::Hidden,
                    });
                }
                Some(variable) if !variable.has(NON_VOLATILE) => {
                    return Err(Refused::RuntimeVolatile);
                }
                None if !removes && !is_stored => return Err(Refused::RuntimeAttributes),
                _ => {}
            }
        }

        if removes {
            let old = existing.ok_or(Refused::NotFound)?.clone();
            return Ok(self.change(&old, None));
        }
        if existing.is_some_and(|old| old.attributes != attributes) {
            return Err(Refused::OtherAttributes);
        }
        let fits =
            |p: &Policy| attributes & p.required == p.required && attributes & p.forbidden == 0;
        if !policy.is_none_or(fits) {
            return Err(Refused::PolicyAttributes);
        }
        if is_append && data.is_empty() {
            return Ok(Change::Done);
        }

        let kept = match existing {
            Some(old) if is_append => &*old.value,
            _ => &[],
        };
        let len = kept.len() + data.len();
        let fits = |p: &Policy| len >= p.min as usize && (p.max == 0 || len <= p.max as usize);
        if !policy.is_none_or(fits) {
            return Err(Refused::PolicySize);
        }
        if 2 * (id.name.len() + 1) + len > MAX_VARIABLE {
            return Err(Refused::VariableSize);
        }
        let value = [kept, data].concat();
        if !standard::is_possible(id, attributes, &value) {
            return Err(Refused::Standard);
        }
        if existing.is_some_and(|old| old.value == value) {
            return Ok(Change::Done);
        }
        let new = Variable {
            guid: id.guid,
            name: id.name.clone(),
            attributes,
            value,
            time: None,
            signer: None,
        };
        self.check_room(existing, &new)?;
        Ok(self.change(&new.clone(), Some(new)))
    }

    fn check_room(&self, old: Option<&Variable>, new: &Variable) -> Result<(), Refused> {
        let ((count, bytes), limit) = match new.has(NON_VOLATILE) {
            true => (used(&self.content.variables, |v| !v.is_key()), self.limit()),
            false => (used(&self.volatile.0, |_| true), VOLATILE),
        };
        let old_len = old.map_or(0, Variable::stored_len);
        // The guest can still tidy up if something else has used the room of the firmware.
        if old.is_some() && new.stored_len() <= old_len {
            return Ok(());
        }
        let count = count + usize::from(old.is_none());
        let bytes = bytes - old_len + new.stored_len();
        match count <= limit.count && bytes <= limit.bytes {
            true => Ok(()),
            false => Err(Refused::Capacity),
        }
    }

    /// `variable` tells the name, and where it is.
    fn change(&mut self, variable: &Variable, new: Option<Variable>) -> Change {
        let id = variable.id();
        let edit = |list: &mut Vec<Variable>| match (find(list, &id), new) {
            (Ok(at), Some(new)) => list[at] = new,
            (Ok(at), None) => drop(list.remove(at)),
            (Err(at), Some(new)) => list.insert(at, new),
            (Err(_), None) => {}
        };
        if variable.has(NON_VOLATILE) {
            let mut content = self.content.clone();
            edit(&mut content.variables);
            return Change::Store(content);
        }
        edit(&mut self.volatile.0);
        Change::Done
    }
}

#[derive(Debug, Clone, Copy)]
struct Limit {
    bytes: usize,
    count: usize,
}

const VOLATILE: Limit = Limit {
    bytes: MAX_VOLATILE_BYTES,
    count: MAX_VOLATILE_COUNT,
};

/// Whether UEFI has these attributes in this combination. All of them can be missing.
fn check_attributes(attributes: u32) -> Result<(), Refused> {
    const KNOWN: u32 = NON_VOLATILE | BOOT | RUNTIME | ERROR_RECORD | SIGNED | OTHER_SIGNATURES;
    const STORED: u32 = NON_VOLATILE | BOOT | RUNTIME;
    if attributes & !KNOWN != 0 {
        return Err(Refused::Attributes);
    }
    if attributes & OTHER_SIGNATURES != 0 {
        return Err(Refused::SignatureKind);
    }
    let has = |all| attributes & all == all;
    let has_access = attributes & (BOOT | RUNTIME) != 0;
    if has(RUNTIME) && !has(BOOT) || has_access && has(ERROR_RECORD) && !has(STORED) {
        return Err(Refused::Attributes);
    }
    Ok(())
}

/// The position of the variable, or where it belongs.
fn find(variables: &[Variable], id: &Id) -> Result<usize, usize> {
    variables.binary_search_by(|v| (v.guid, &v.name).cmp(&(id.guid, &id.name)))
}
