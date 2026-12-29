//! What the generations show, besides the reason of a [`Refusal`](super::Refusal) (4.6 in
//! `docs/spec/03-firmware-boot/04-ownership-record.md`).

use std::cmp::Ordering;

use super::{Contents, Generation, StartRequest, Usage};

/// Something that whoever wants to go on has to know first, whatever the reason of the refusal is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Evidence {
    /// The store is not the one of the record. Their numbers cannot be compared, so nobody can say
    /// whether the record is the last one.
    OtherStore,
    /// There are UEFI variables that are newer than the record. It can be an older copy, and the VM can
    /// have run after it was written.
    OldRecord,
    /// There are two contents with the same number, so two copies of the store were used.
    TwoHistories,
}

/// Compares everything that is known about the UEFI variables with the record. The other process tells
/// what the store has, so this proves nothing.
///
/// This does not depend on the reason of a refusal, so that no reason can hide it. It is empty for a VM
/// that does not keep its UEFI variables.
pub fn evidence(record: &Contents, request: &StartRequest) -> Vec<Evidence> {
    let Some(store) = &request.variables else {
        return Vec::new();
    };
    let used = || request.found.variables.iter().chain(store.newest());
    let recorded = record.generations.variables.as_ref();
    let is_same_store = |shown: &&Generation| recorded.is_none_or(|r| r.store == shown.store);
    let compare =
        |shown: &Generation| recorded.map(|r| (shown.number.cmp(&r.number), *shown == *r));

    let is_later_owner = |shown: &Generation| shown.number.owner > record.owner.number;
    // After a VM was killed, the generations that it has written are newer than the record.
    let was_killed = record.usage == Usage::InUse
        && recorded.is_some_and(|r| r.number.owner == record.owner.number);
    let is_newer = |shown: &Generation| {
        compare(shown).is_some_and(|(order, _)| order == Ordering::Greater) && !was_killed
    };
    let is_other_content = |shown: &Generation| {
        compare(shown).is_some_and(|(order, is_same)| order.is_eq() && !is_same)
    };

    let mut all = Vec::new();
    if !used()
        .chain(store.prepared())
        .all(|shown| is_same_store(&shown))
    {
        all.push(Evidence::OtherStore);
    }
    let compared = || used().chain(store.saved()).filter(is_same_store);
    // Whoever changes the keys of a stopped VM prepares a newer one, which is not the last state yet.
    let prepared = || store.prepared().iter().filter(is_same_store);
    if compared().any(is_newer) || compared().chain(prepared()).any(is_later_owner) {
        all.push(Evidence::OldRecord);
    }
    if compared().chain(prepared()).any(is_other_content) {
        all.push(Evidence::TwoHistories);
    }
    all
}
