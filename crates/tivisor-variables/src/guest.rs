//! The requests of the guest, and the answers to them (07-variable-interface.md, 3).
//!
//! The guest can send anything. What is wrong with a request becomes an answer. Only what the device of
//! the VMM would never send ends the connection.

use crate::content::{Content, MAX_VARIABLE};
use crate::names::{Guid, Id};
use crate::policy::{Policy, name_of};
use crate::results::Refused;
use crate::rules::{Change, Room, Variables};

/// The GUID and the length of what follows.
const HEADER_LEN: usize = 24;
/// ed32d533-99e6-4209-9cc0-2d72cdd998a7.
const VARIABLES: Guid = [
    0x33, 0xd5, 0x32, 0xed, 0xe6, 0x99, 0x09, 0x42, 0x9c, 0xc0, 0x2d, 0x72, 0xcd, 0xd9, 0x98, 0xa7,
];
/// da1b0d11-d1a7-46c4-9dc9-f3714875c6eb.
const POLICIES: Guid = [
    0x11, 0x0d, 0x1b, 0xda, 0xa7, 0xd1, 0xc4, 0x46, 0x9d, 0xc9, 0xf3, 0x71, 0x48, 0x75, 0xc6, 0xeb,
];
/// The number of the function and the result.
const VARIABLE_HEADER_LEN: usize = 16;
/// The longest body of a request for variables.
const MAX_BODY: u64 = 65_496;

/// The VMM has sent something that its device must not accept. Nobody knows what it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WrongRequest;

/// What happens with a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Handled {
    /// This is the answer.
    Answer(Vec<u8>),
    /// This content has to be stored before [`Pending::answer`].
    Store(Content, Pending),
}

/// An answer that depends on whether a change can be stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pending(Vec<u8>);

impl Pending {
    pub(crate) fn answer(self, result: Result<(), Refused>) -> Vec<u8> {
        let mut request = self.0;
        set_result(&mut request, HEADER_LEN + 8, result);
        request
    }
}

fn set_result(request: &mut [u8], at: usize, result: Result<(), Refused>) {
    let code = result.map_or_else(Refused::code, |()| 0);
    put(request, at, &code.to_le_bytes());
}

/// The caller knows that there is room.
fn put(bytes: &mut [u8], at: usize, data: &[u8]) {
    bytes[at..at + data.len()].copy_from_slice(data);
}

/// The next bytes of a request, whose length the guest chooses.
fn array<const N: usize>(bytes: &[u8], at: usize) -> Result<[u8; N], Refused> {
    let found = bytes.get(at..).and_then(|rest| rest.first_chunk());
    found.copied().ok_or(Refused::Length)
}

fn long(bytes: &[u8], at: usize) -> Result<u64, Refused> {
    array(bytes, at).map(u64::from_le_bytes)
}

fn number(bytes: &[u8], at: usize) -> Result<u32, Refused> {
    array(bytes, at).map(u32::from_le_bytes)
}

/// Both parts after `at`, one after the other. `None` for a length means that it does not fit.
fn parts(body: &[u8], at: usize, first: u64, second: u64) -> Result<(&[u8], &[u8]), Refused> {
    let len = |len: u64| usize::try_from(len).map_err(|_| Refused::Length);
    let (first, second) = (len(first)?, len(second)?);
    let rest = body.get(at..).ok_or(Refused::Length)?;
    let (first, rest) = rest.split_at_checked(first).ok_or(Refused::Length)?;
    let second = rest.get(..second).ok_or(Refused::Length)?;
    Ok((first, second))
}

/// The name of one variable, which is never empty.
fn id(guid: Guid, name: &[u8]) -> Result<Id, Refused> {
    let name = name_of(name).filter(|name| !name.is_empty());
    name.map(|name| Id { guid, name }).ok_or(Refused::Name)
}

/// Answers a request, or tells what has to be stored for it. The answer has the length of the request,
/// and what it does not use stays as it was.
pub(crate) fn handle(
    variables: &mut Variables,
    mut request: Vec<u8>,
) -> Result<Handled, WrongRequest> {
    let (header, body) = request
        .split_first_chunk_mut::<HEADER_LEN>()
        .ok_or(WrongRequest)?;
    let (guid, len) = header.split_at(16);
    if len != (body.len() as u64).to_le_bytes() {
        return Err(WrongRequest);
    }
    if *guid == POLICIES {
        const RESULT: usize = 12;
        if body.len() < RESULT + 8 {
            return Err(WrongRequest);
        }
        let result = policy(variables, body);
        set_result(body, RESULT, result);
        return Ok(Handled::Answer(request));
    }
    if *guid != VARIABLES {
        return Err(WrongRequest);
    }
    let (header, body) = body
        .split_first_chunk_mut::<VARIABLE_HEADER_LEN>()
        .ok_or(WrongRequest)?;
    let function = header.first_chunk().map_or(0, |f| u64::from_le_bytes(*f));
    let result = match function {
        1 => get(variables, body),
        2 => next(variables, body),
        3 => match set(variables, body) {
            Ok(Change::Store(content)) => return Ok(Handled::Store(content, Pending(request))),
            result => result.map(|_| ()),
        },
        4 => room(variables, body),
        // The device tells the phase in another way.
        5 | 6 => return Err(WrongRequest),
        8 => lock(variables, body),
        11 => array::<8>(body, 0).map(|_| put(body, 0, &MAX_BODY.to_le_bytes())),
        _ => Err(Refused::Function),
    };
    set_result(&mut request, HEADER_LEN + 8, result);
    Ok(Handled::Answer(request))
}

/// The items before the name, for functions 1 and 3: the GUID, the lengths of the value and of the
/// name, and the attributes.
const ACCESS_LEN: usize = 36;

fn get(variables: &Variables, body: &mut [u8]) -> Result<(), Refused> {
    let attributes_at = 32;
    let guid = array(body, 0)?;
    number(body, attributes_at)?;
    let (value_len, name_len) = (long(body, 16)?, long(body, 24)?);
    let (name, room) = parts(body, ACCESS_LEN, name_len, value_len)?;
    let (name_len, room) = (name.len(), room.len());
    let found = variables.get(&id(guid, name)?)?;
    put(body, 16, &(found.value.len() as u64).to_le_bytes());
    put(body, attributes_at, &found.attributes.to_le_bytes());
    if found.value.len() > room {
        return Err(Refused::Room);
    }
    put(body, ACCESS_LEN + name_len, &found.value);
    Ok(())
}

fn set(variables: &mut Variables, body: &[u8]) -> Result<Change, Refused> {
    let guid = array(body, 0)?;
    let attributes = number(body, 32)?;
    let (name, value) = parts(body, ACCESS_LEN, long(body, 24)?, long(body, 16)?)?;
    variables.set(&id(guid, name)?, attributes, value)
}

fn next(variables: &Variables, body: &mut [u8]) -> Result<(), Refused> {
    /// The GUID, and the room for the name.
    const FIXED_LEN: usize = 24;
    let guid = array(body, 0)?;
    let room = long(body, 16)?;
    let (name, _) = parts(body, FIXED_LEN, room, 0)?;
    let (characters, _) = name.as_chunks::<2>();
    let end = characters.iter().position(|c| *c == [0, 0]);
    let end = end.ok_or(Refused::Name)?;
    let room = name.len();
    let after = match end {
        0 => None,
        end => Some(id(guid, &name[..2 * (end + 1)])?),
    };
    let next = variables.next(after.as_ref())?;
    let units = next.name.iter().chain(&[0]);
    let name: Vec<u8> = units.flat_map(|c| c.to_le_bytes()).collect();
    put(body, 16, &(name.len() as u64).to_le_bytes());
    if name.len() > room {
        return Err(Refused::Room);
    }
    put(body, 0, &next.guid);
    put(body, FIXED_LEN, &name);
    Ok(())
}

fn room(variables: &Variables, body: &mut [u8]) -> Result<(), Refused> {
    let Room { total, free } = variables.room(number(body, 24)?)?;
    for (at, value) in [(0, total), (8, free), (16, MAX_VARIABLE as u64)] {
        put(body, at, &value.to_le_bytes());
    }
    Ok(())
}

fn lock(variables: &mut Variables, body: &[u8]) -> Result<(), Refused> {
    let guid = array(body, 0)?;
    let (name, _) = parts(body, 24, long(body, 16)?, 0)?;
    variables.policies().lock(id(guid, name)?)
}

fn policy(variables: &mut Variables, body: &mut [u8]) -> Result<(), Refused> {
    const SIGNATURE: [u8; 4] = *b"VCPC";
    const VERSION: u32 = 1;
    /// The signature, the version, the command and the result.
    const HEADER_LEN: usize = 20;
    if array(body, 0)? != SIGNATURE || number(body, 4)? != VERSION {
        return Err(Refused::Policy);
    }
    match number(body, 8)? {
        // Whether policies have an effect.
        2 => {
            *body.get_mut(HEADER_LEN).ok_or(Refused::Length)? = 1;
            Ok(())
        }
        3 => {
            let policy = Policy::from_guest(&body[HEADER_LEN..]);
            // Then the reason is the same whatever the policy is.
            match variables.policies().is_closed() {
                true => Err(Refused::PoliciesClosed),
                false => variables.policies().add(policy?),
            }
        }
        5 => {
            variables.policies().close();
            Ok(())
        }
        _ => Err(Refused::Function),
    }
}
