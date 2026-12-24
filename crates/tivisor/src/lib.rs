//! TiVisor: a secure, lightweight VMM for x86 IaaS, built on KVM.
//!
//! Identifiers such as `S-G1` and `D-12` refer to the specification under
//! `docs/spec/`.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs, clippy::undocumented_unsafe_blocks)]

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("TiVisor supports only x86-64 Linux hosts");

pub mod address_map;
pub mod bus;
pub mod control;
mod cpuid;
pub mod host;
mod memory;
pub mod range_map;
pub mod vcpu;
pub mod vm;
