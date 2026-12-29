//! The record that says which host may run a VM, and which state of it is the current one
//! (S-R4, D-20).
//!
//! It prevents that a VM runs twice, and that it silently starts from an old state. Each VM has
//! one record, in another place than its UEFI variables and its TPM.
//!
//! - [`RecordStore`] reads and replaces the record. Whoever has more than one host implements it
//!   with a service that all of them reach, and tests it with [`conformance`].
//! - [`FileStore`] is the implementation for one host.
//! - [`decide`] has the rules for starting a VM. It only handles values.
//! - [`prepare`], [`Prepared::begin`] and [`finish`] apply them around the time in which the VM
//!   runs. [`undo`] is for a VM that did not run at all.
//! - [`read`] and [`VariableStore`] are for a VM that keeps its UEFI variables, and
//!   [`choose_variables`] changes which ones it uses.
//!
//! `docs/spec/03-firmware-boot/04-ownership-record.md` describes the format and the rules.

use std::fmt;
use std::io;

pub mod conformance;
mod evidence;
#[cfg(not(miri))]
mod file;
mod host;
mod record;
mod start;
mod steps;
#[cfg(test)]
pub(crate) mod tests;
mod variables;

pub use evidence::{Evidence, evidence};
#[cfg(not(miri))]
pub use file::{FileStore, LockError, RunLock};
pub use host::HostIdError;
pub use record::{
    Contents, Generations, HostId, Owner, Record, RecordError, Revision, Rollback, Usage,
};
pub use start::{
    Cause, Claim, OtherStore, OwnershipError, Problems, Refusal, Report, RestoredFrom, Start,
    StartRequest, StoreKind, UnclearVariables, Unverified, decide, register_rollback,
};
#[cfg(not(miri))]
pub use start::{Current, FinishError, Prepared, Started, begin, finish, prepare, read, undo};
pub use steps::Step;
pub use tivisor_common::generation::{Generation, GenerationNumber, StoreId, TextError};
#[cfg(not(miri))]
pub use variables::choose_variables;
pub use variables::{ReplacedVariables, VariableStore, VariablesAtStart, VariablesChoice};

/// Where the record of one VM is.
///
/// An implementation has to pass [`conformance::check`].
pub trait RecordStore {
    /// Reads the record. `None` only if it is certain that there is none.
    fn read(&self) -> Result<Option<Record>, StoreError>;

    /// Replaces the record if the stored one still has the revision `expected`. `None` means that
    /// there must not be a record yet.
    ///
    /// Comparing and replacing are one operation: of all calls that expect the same revision,
    /// also from other processes and hosts, at most one succeeds. Success means that the record
    /// survives a loss of power.
    ///
    /// If the stored record is already equal to `record`, including its revision, that is a
    /// success too. A caller that got [`ReplaceError::Unknown`] therefore finds out what happened
    /// by repeating the same call.
    fn replace(&self, expected: Option<Revision>, record: &Record) -> Result<(), ReplaceError>;

    /// Whether the lock belongs to the VM of this record. [`begin`] and [`finish`] refuse another
    /// one.
    ///
    /// Whoever keeps records somewhere else than on this host has to make sure that a VM always
    /// uses the same directory for its lock, and that no other VM does. There is no default,
    /// because it could only accept every lock:
    ///
    /// ```compile_fail,E0046
    /// # use tivisor::ownership::*;
    /// # struct Remote;
    /// impl RecordStore for Remote {
    ///     fn read(&self) -> Result<Option<Record>, StoreError> {
    ///         todo!()
    ///     }
    ///     fn replace(&self, _: Option<Revision>, _: &Record) -> Result<(), ReplaceError> {
    ///         todo!()
    ///     }
    /// }
    /// ```
    ///
    /// ```
    /// # use tivisor::ownership::*;
    /// # struct Remote;
    /// impl RecordStore for Remote {
    ///     // As above.
    /// #   fn read(&self) -> Result<Option<Record>, StoreError> {
    /// #       todo!()
    /// #   }
    /// #   fn replace(&self, _: Option<Revision>, _: &Record) -> Result<(), ReplaceError> {
    /// #       todo!()
    /// #   }
    ///     fn accepts_lock(&self, lock: &RunLock) -> Result<bool, StoreError> {
    ///         todo!()
    ///     }
    /// }
    /// ```
    #[cfg(not(miri))]
    fn accepts_lock(&self, lock: &RunLock) -> Result<bool, StoreError>;
}

/// Why the record could not be read.
#[derive(Debug)]
pub enum StoreError {
    /// The store did not answer, or refused to.
    Io(io::Error),
    /// There is something, but it is not a correct record.
    Record(RecordError),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "cannot access the ownership record: {e}"),
            Self::Record(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<RecordError> for StoreError {
    fn from(e: RecordError) -> Self {
        Self::Record(e)
    }
}

/// Why the record was not replaced.
#[derive(Debug)]
pub enum ReplaceError {
    /// The stored record has another revision than expected. Nothing changed.
    Conflict,
    /// Something failed before the record changed. It will not change later either.
    NotReplaced(StoreError),
    /// Something failed, and the record can be the old one or the new one.
    Unknown(io::Error),
}

impl fmt::Display for ReplaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict => write!(f, "somebody else changed the ownership record"),
            Self::NotReplaced(e) => write!(f, "the ownership record was not changed: {e}"),
            Self::Unknown(e) => write!(
                f,
                "it is not known whether the ownership record was changed: {e}"
            ),
        }
    }
}

impl std::error::Error for ReplaceError {}

impl<E: Into<StoreError>> From<E> for ReplaceError {
    fn from(e: E) -> Self {
        Self::NotReplaced(e.into())
    }
}
