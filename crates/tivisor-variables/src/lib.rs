//! The UEFI variables of a VM, in a process of their own (D-15).
//!
//! `docs/spec/03-firmware-boot/06-variable-service.md` describes this process. It
//! refuses all changes that need a signature.
//!
//! - [`content`]: the variables, and the bytes of a file with all of them
//! - [`store`]: the files, and which one is the current one
//! - `rules`, `policy`, `standard`, `names`, `results`: what the guest can do. No files or sockets
//! - `guest`: its requests and answers as bytes
//! - `state`: what the saved data of a VM have
//! - `serve`: one VMM, from its first request to its last
//! - `keep`: a parent that starts `serve` again after a failure
//! - `process`, `program`, `arguments`: the start, the connection and the restrictions
//!
//! This is only for TiVisor. It is not an interface for other programs and can change at any time.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs, clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("TiVisor supports only x86-64 Linux hosts");

mod arguments;
pub mod content;
mod directory;
mod guest;
mod keep;
mod log;
mod names;
mod policy;
mod process;
mod program;
mod rate;
mod results;
mod rules;
mod serve;
mod standard;
mod state;
pub mod store;
#[cfg(test)]
mod tests;

pub use program::main;
