//! The UEFI variables of a VM, in a process of their own (D-15).
//!
//! `docs/spec/03-firmware-boot/06-variable-service.md` describes this process. So far, there is only
//! the part that stores the variables (6), and nothing uses it yet.
//!
//! - [`content`]: the variables, and the bytes of a file with all of them
//! - [`store`]: the files, and which one is the current one
//!
//! This is only for TiVisor. It is not an interface for other programs and can change at any time.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs, clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("TiVisor supports only x86-64 Linux hosts");

pub mod content;
mod directory;
pub mod store;
#[cfg(test)]
mod tests;
