//! What the programs of TiVisor have in common.
//!
//! This is only for them. It is not an interface for other programs and can change at any time.
//!
//! - [`seccomp`]: which system calls a thread can make
//! - [`landlock`]: which files it can open or remove
//! - [`process`]: privileges and memory of the process
//! - [`codec`]: how values become bytes, and back
//! - [`sha256`]: a hash
//! - [`generation`]: how a state of the UEFI variables or the TPM is named
//! - [`variables`]: the messages between the VMM and the process with the UEFI variables
//! - [`random`]: random names
//! - [`open_file`]: what the host knows about an open file
//!
//! What a program restricts, when and in which order, is a part of that program. Identifiers such
//! as `D-41` refer to the specification under `docs/spec/`.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs, clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("TiVisor supports only x86-64 Linux hosts");

// The tests share a file with those of the crate `tivisor`.
#[cfg(test)]
extern crate self as tivisor_common;
#[cfg(test)]
#[path = "../tests/common/filter.rs"]
mod filter;
#[cfg(test)]
#[path = "../tests/common/variable_peer.rs"]
mod variable_peer;

pub mod codec;
pub mod generation;
pub mod landlock;
pub mod open_file;
pub mod process;
pub mod random;
pub mod seccomp;
pub mod sha256;
pub mod variables;

use std::io;

fn check(result: libc::c_long) -> io::Result<()> {
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}
