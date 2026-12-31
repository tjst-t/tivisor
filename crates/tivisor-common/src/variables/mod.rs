//! How the VMM and the process with the UEFI variables talk to each other (D-60).
//!
//! `docs/spec/03-firmware-boot/06-variable-service.md` (3 and 4.1) describes the messages, their order
//! and the limits. The VMM uses the [`Client`], and the other process the [`Server`]. **Neither
//! trusts the other one.** Every length and number is checked before memory is allocated for it, and
//! whatever is not correct ends the connection.
//!
//! The UEFI variables themselves are not known here. The requests of the guest and the state in the
//! saved data are only bytes.

mod client;
mod messages;
mod order;
mod packet;
pub mod restart;
mod server;
mod socket;
#[cfg(test)]
mod tests;

use std::{fmt, io};

pub use client::{Client, Progress, Timeouts};
pub use messages::{
    Candidate, GuestRequest, Hello, Image, Kind, MAX_NOTE, MAX_REQUEST, MAX_SAVED, MAX_UNUSED,
    MIN_REQUEST, Note, Opened, Outcome, PROGRAM, Phase, Recorded, Refusal, Reply, Request, Saved,
    VERSION,
};
pub use packet::MAX_CONTENT;
pub use server::Server;
pub use socket::add_calls;

use crate::codec;

/// What is wrong with a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// A packet, or the order of the messages.
    Packet(&'static str),
    /// What the message says.
    Content(codec::Error),
}

impl From<&'static str> for Problem {
    fn from(text: &'static str) -> Self {
        Self::Packet(text)
    }
}

impl From<codec::Error> for Problem {
    fn from(error: codec::Error) -> Self {
        Self::Content(error)
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Packet(text) | Self::Content(codec::Error::Value(text)) => write!(f, "{text}"),
            Self::Content(codec::Error::Truncated) => write!(f, "a message ends too early"),
            Self::Content(codec::Error::ExtraData) => write!(f, "a message goes on after its end"),
            Self::Content(codec::Error::TooMany { count, max }) => {
                write!(f, "a list has {count} items, but {max} is the limit")
            }
            Self::Content(codec::Error::Memory) => write!(f, "a message needs too much memory"),
        }
    }
}

/// Why the connection has ended. It is closed then, and never used again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// The other process has closed it, or has ended.
    Closed,
    /// The other process was too slow.
    TimedOut,
    /// Something is wrong with a message. Nobody knows what the other process does.
    Invalid(Problem),
    /// The host failed, with this error number.
    Host(i32),
}

impl<T: Into<Problem>> From<T> for Fault {
    fn from(problem: T) -> Self {
        Self::Invalid(problem.into())
    }
}

impl From<io::Error> for Fault {
    fn from(error: io::Error) -> Self {
        match error.raw_os_error() {
            Some(libc::EPIPE | libc::ECONNRESET) => Self::Closed,
            error => Self::Host(error.unwrap_or(libc::EIO)),
        }
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => write!(f, "the other process has closed the connection"),
            Self::TimedOut => write!(f, "the other process has not answered in time"),
            Self::Invalid(problem) => write!(f, "a message is not correct: {problem}"),
            Self::Host(error) => write!(
                f,
                "the connection failed: {}",
                io::Error::from_raw_os_error(*error)
            ),
        }
    }
}

impl std::error::Error for Fault {}
