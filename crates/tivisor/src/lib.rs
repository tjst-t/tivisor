//! TiVisor: a secure, lightweight VMM for x86 IaaS, built on KVM.
//!
//! Identifiers such as `S-G1` and `D-12` refer to the specification under
//! `docs/spec/`.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs, clippy::undocumented_unsafe_blocks)]

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("TiVisor supports only x86-64 Linux hosts");

mod acpi;
pub mod address_map;
mod aml;
pub mod bus;
pub mod config_space;
pub mod control;
mod cpuid;
pub mod host;
pub mod interrupts;
mod ioapic;
pub mod linux;
mod memory;
pub mod pci;
pub mod power;
pub mod range_map;
pub mod serial;
pub mod vcpu;
pub mod vm;
