//! Policies and locks, with which the firmware protects its variables (07-variable-interface.md, 3.3
//! and 4).
//!
//! They count from the end of DXE, not from their registration, because the firmware writes the same
//! variables after that. Then nobody can add more until the next reset.

use tivisor_common::codec::{Error, LIST_MIN_LEN};
use tivisor_common::{codes, record};

use crate::names::{Id, is_hex};
use crate::results::Refused;

/// How many policies and locks there can be together.
pub(crate) const MAX_COUNT: usize = 512;
/// How many bytes they can need together, in saved data.
pub(crate) const MAX_BYTES: usize = 64 << 10;

/// The length of a policy without the names.
const FIXED_LEN: usize = 44;
const VERSION: u32 = 0x0001_0000;
/// Stands for one digit of a hexadecimal number in the name of a policy.
const DIGIT: u16 = b'#' as u16;

/// When a variable cannot be changed any more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Lock {
    Never,
    Always,
    /// If the variable exists.
    Created,
    /// If another variable has this value.
    State(Box<State>),
}

codes!(Error; Lock: u8 as "the lock of a policy" {
    Never = 0,
    Always = 1,
    Created = 2,
    State(state: Box<State>) = 3,
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct State {
    pub(crate) id: Id,
    pub(crate) value: u8,
}

record!(Error; State { id: Id, value: u8 });

/// What variables have to be like.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Policy {
    /// The name can have [`DIGIT`]. Without a name, it is for everything with the GUID.
    pub(crate) id: Id,
    pub(crate) min: u32,
    /// Zero means that nothing limits it.
    pub(crate) max: u32,
    pub(crate) required: u32,
    pub(crate) forbidden: u32,
    pub(crate) lock: Lock,
}

record!(Error; Policy {
    id: Id,
    min: u32,
    max: u32,
    required: u32,
    forbidden: u32,
    lock: Lock,
} check |policy: &Policy| match policy.is_possible() {
    true => Ok(()),
    false => Err("a policy that contradicts itself"),
});

impl Policy {
    fn is_possible(&self) -> bool {
        let has_state = match &self.lock {
            Lock::State(state) => !state.id.name.is_empty() && !state.id.is_too_long(),
            _ => true,
        };
        !self.id.is_too_long()
            && (self.max == 0 || self.min <= self.max)
            && self.required & self.forbidden == 0
            && has_state
    }

    /// Reads a policy of the guest. Whatever comes after its size is not looked at.
    pub(crate) fn from_guest(data: &[u8]) -> Result<Self, Refused> {
        let fixed = data.first_chunk::<FIXED_LEN>().ok_or(Refused::Length)?;
        let number = |at: usize| u32::from_le_bytes([0, 1, 2, 3].map(|i| fixed[at + i]));
        let short = |at: usize| usize::from(u16::from_le_bytes([fixed[at], fixed[at + 1]]));
        let (size, name_at) = (short(4), short(6));
        if number(0) != VERSION || size < FIXED_LEN {
            return Err(Refused::Policy);
        }
        let entry = data.get(..size).ok_or(Refused::Length)?;
        if name_at < FIXED_LEN {
            return Err(Refused::Policy);
        }
        let (rest, name) = entry.split_at_checked(name_at).ok_or(Refused::Policy)?;
        let mut guid = [0; 16];
        guid.copy_from_slice(&fixed[8..24]);
        let lock = match fixed[40] {
            0 => Lock::Never,
            1 => Lock::Always,
            2 => Lock::Created,
            3 => {
                let rest = &rest[FIXED_LEN..];
                let (guid, rest) = rest.split_first_chunk().ok_or(Refused::Policy)?;
                // The second byte is only for the alignment.
                let ([value, _], name) = rest.split_first_chunk().ok_or(Refused::Policy)?;
                Lock::State(Box::new(State {
                    id: Id {
                        guid: *guid,
                        name: name_of(name).ok_or(Refused::Policy)?,
                    },
                    value: *value,
                }))
            }
            _ => return Err(Refused::Policy),
        };
        let name = match name {
            [] => Vec::new(),
            name => name_of(name).ok_or(Refused::Policy)?,
        };
        let policy = Self {
            id: Id { guid, name },
            min: number(24),
            max: number(28),
            required: number(32),
            forbidden: number(36),
            lock,
        };
        match policy.is_possible() {
            true => Ok(policy),
            false => Err(Refused::Policy),
        }
    }

    /// How exactly it names the variable: smaller numbers are better. `None` if it is for others.
    fn distance(&self, id: &Id) -> Option<usize> {
        if self.id.guid != id.guid {
            return None;
        }
        let name = &self.id.name;
        if *name == id.name {
            return Some(0);
        }
        if name.is_empty() {
            return Some(usize::MAX);
        }
        let fits = |(own, other): (&u16, &u16)| own == other || *own == DIGIT && is_hex(*other);
        let is_for = name.len() == id.name.len() && name.iter().zip(&id.name).all(fits);
        is_for.then(|| name.iter().filter(|c| **c == DIGIT).count())
    }

    fn stored_len(&self) -> usize {
        // Four numbers and the kind of the lock.
        let fixed = 4 * size_of::<u32>() + size_of::<u8>();
        let state = match &self.lock {
            Lock::State(state) => state.id.stored_len() + size_of::<u8>(),
            _ => 0,
        };
        self.id.stored_len() + fixed + state
    }
}

/// A name with a zero at its end and nowhere else. It can be empty.
pub(crate) fn name_of(bytes: &[u8]) -> Option<Vec<u16>> {
    let (characters, []) = bytes.as_chunks::<2>() else {
        return None;
    };
    let mut name: Vec<_> = characters.iter().map(|c| u16::from_le_bytes(*c)).collect();
    (name.pop() == Some(0) && !name.contains(&0)).then_some(name)
}

/// All policies and locks.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Policies {
    /// The firmware has finished before the end of DXE.
    is_closed: bool,
    policies: Vec<Policy>,
    /// These variables cannot be changed, whatever a policy says about them.
    locks: Vec<Id>,
}

record!(Error; Policies {
    is_closed: bool,
    policies: Vec<Policy> [MAX_COUNT],
    locks: Vec<Id> [MAX_COUNT],
} check Policies::check);

impl Policies {
    fn check(&self) -> Result<(), &'static str> {
        let has_twice = |ids: Vec<&Id>| (1..ids.len()).any(|i| ids[..i].contains(&ids[i]));
        let policies = self.policies.iter().map(|policy| &policy.id).collect();
        if has_twice(policies) || has_twice(self.locks.iter().collect()) {
            return Err("two policies for the same variable");
        }
        if self.locks.iter().any(|id| id.name.is_empty()) {
            return Err("a lock without a name");
        }
        let (count, bytes) = self.used();
        match count <= MAX_COUNT && bytes <= MAX_BYTES {
            true => Ok(()),
            false => Err("too many policies"),
        }
    }

    /// Everything counts here, so that no way to add something can forget the limits.
    fn used(&self) -> (usize, usize) {
        let policies = self.policies.iter().map(Policy::stored_len);
        let locks = self.locks.iter().map(Id::stored_len);
        let count = self.policies.len() + self.locks.len();
        (count, policies.chain(locks).sum())
    }

    fn check_room(&self, len: usize) -> Result<(), Refused> {
        let (count, bytes) = self.used();
        match count < MAX_COUNT && bytes + len <= MAX_BYTES {
            true => Ok(()),
            false => Err(Refused::PolicyCapacity),
        }
    }

    /// Accepts nothing more until the next reset.
    pub(crate) fn close(&mut self) {
        self.is_closed = true;
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.is_closed
    }

    pub(crate) fn add(&mut self, policy: Policy) -> Result<(), Refused> {
        if self.is_closed {
            return Err(Refused::PoliciesClosed);
        }
        if self.policies.iter().any(|other| other.id == policy.id) {
            return Err(Refused::PolicyExists);
        }
        self.check_room(policy.stored_len())?;
        self.policies.push(policy);
        Ok(())
    }

    /// Success if it is locked already. A policy for the same variable does not matter, because one
    /// that allows everything would otherwise make the lock useless.
    pub(crate) fn lock(&mut self, id: Id) -> Result<(), Refused> {
        if self.is_closed {
            return Err(Refused::LocksClosed);
        }
        if id.is_too_long() {
            return Err(Refused::VariableSize);
        }
        if !self.locks.contains(&id) {
            self.check_room(id.stored_len())?;
            self.locks.push(id);
        }
        Ok(())
    }

    /// Only the policy that names the variable most exactly counts.
    pub(crate) fn find(&self, id: &Id) -> Option<&Policy> {
        let fitting = self.policies.iter();
        let fitting = fitting.filter_map(|policy| Some((policy.distance(id)?, policy)));
        fitting
            .min_by_key(|(distance, _)| *distance)
            .map(|(_, policy)| policy)
    }

    /// `value` gives the value of any variable that exists, as the guest reads it.
    pub(crate) fn is_locked(&self, id: &Id, value: impl Fn(&Id) -> Option<Vec<u8>>) -> bool {
        let by_policy = |policy: &Policy| match &policy.lock {
            Lock::Never => false,
            Lock::Always => true,
            Lock::Created => value(id).is_some(),
            Lock::State(state) => value(&state.id).as_deref() == Some(&[state.value]),
        };
        self.locks.contains(id) || self.find(id).is_some_and(by_policy)
    }
}

// The smallest list of names, so that `used` counts what is written.
const _: () = assert!(LIST_MIN_LEN == 4);
