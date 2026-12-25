//! JSON for the management API, as far as the API needs it. The rules are in 2.2 and 11 of
//! `docs/spec/02-management-api/02-vmm-socket.md`.
//!
//! What is read is not trusted. It can be wrong or made to use much time or memory, so each limit
//! is checked before anything is allocated for it. What is written is always valid JSON, whatever
//! the strings contain, and never longer than a message may be.
//!
//! ```text
//! let message = read_message(bytes, Limits::REQUEST)?;
//! // Only takes the request apart. It is carried out after the outermost `read` has succeeded.
//! // Each member is taken once, and each error is returned or ends the connection.
//! let request = message.read(|members| {
//!     oneway = members.optional("oneway").map_err(|_| Error::Close)?.unwrap_or(false);
//!     let method: String = members.required("method")?;
//!     members.object("parameters", |parameters| match method.as_str() {
//!         "Pause" => Ok(Request::Pause {
//!             timeout_ms: parameters.optional("timeout_ms")?,
//!         }),
//!         _ => Err(Error::MethodNotFound),
//!     })
//! })?;
//!
//! let bytes = write_message(|message| {
//!     message.member("parameters").object(|parameters| {
//!         parameters.member("boot").integer(boot);
//!         parameters.member("message").shortened(text_of_the_guest, 1024);
//!     });
//! })?;
//! ```
//!
//! The tests are in `tests/json.rs`, because they count what is allocated. They include this file
//! by its path, and find the other two only if its name is `mod.rs`.

mod reader;
mod writer;

#[cfg(test)]
pub(crate) use reader::Value;
pub(crate) use reader::{
    FromValue, InvalidParameter, Limits, Malformed, Members, Object, read_message,
};
pub(crate) use writer::{
    ObjectWriter, TooLong, UnwritableRequest, ValueWriter, write_message, write_request,
};

/// The largest message in bytes, with the NUL byte at its end.
pub(crate) const MESSAGE_SIZE: usize = 64 * 1024;

/// The largest integer, and without its sign also the smallest. Clients that read all numbers as
/// floating-point numbers of 64 bits get these without a change.
const MAX_INTEGER: i64 = (1 << 53) - 1;
