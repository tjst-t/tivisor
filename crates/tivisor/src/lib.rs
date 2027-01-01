//! TiVisor: a secure, lightweight VMM for x86 IaaS, built on KVM.
//!
//! Identifiers such as `S-G1` and `D-12` refer to the specification under
//! `docs/spec/`.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs, clippy::undocumented_unsafe_blocks)]
#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("TiVisor supports only x86-64 Linux hosts");

// For all tests of machine code, so it has to be first.
#[cfg(test)]
#[macro_use]
#[path = "../tests/common/mod.rs"]
mod machine_code;
#[cfg(test)]
#[path = "../tests/common/boot.rs"]
mod boot;
#[cfg(test)]
#[path = "../tests/common/directory.rs"]
mod directory;
#[cfg(test)]
#[path = "../tests/common/efi.rs"]
mod efi;
#[cfg(test)]
#[path = "../../tivisor-common/tests/common/filter.rs"]
mod filter;
#[cfg(test)]
#[path = "../tests/common/lists.rs"]
mod lists;
#[cfg(test)]
#[path = "../tests/common/mock_vfio.rs"]
mod mock_vfio;
#[cfg(test)]
#[path = "../tests/common/stuck.rs"]
mod stuck;
#[cfg(test)]
#[path = "../tests/common/pci.rs"]
#[allow(dead_code, reason = "other tests use the rest")]
mod test_device;
#[cfg(test)]
#[path = "../tests/common/uefi.rs"]
mod uefi;

// Some modules in `tests/common` are also in the tests of this crate.
#[cfg(test)]
extern crate self as tivisor;

mod acpi;
pub mod address_map;
mod aml;
pub mod api;
pub mod bars;
pub mod blockers;
pub mod bus;
pub mod clock;
pub mod config_space;
pub mod control;
mod cpuid;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "no VM can add a device while it runs yet")
)]
mod device_files;
pub mod device_names;
pub mod device_state;
pub mod devices;
mod dirty;
mod ending;
pub mod firmware;
mod fw_cfg;
pub mod host;
mod host_files;
mod host_work;
mod hotplug;
mod hotplug_registers;
#[cfg(test)]
mod input_tests;
pub mod interrupts;
mod ioapic;
// Public only for the command `tivisor`.
#[doc(hidden)]
pub mod isolation;
#[expect(
    dead_code,
    unused_imports,
    reason = "some parts are only for later methods of the API"
)]
mod json;
mod limit;
pub mod linux;
mod lpc;
pub mod machine;
mod memory;
pub mod msix;
pub mod on_panic;
pub mod ownership;
pub mod pci;
mod pci_layout;
mod pci_list;
mod pci_slot;
mod pci_state;
pub mod pm_timer;
pub mod power;
pub mod range_map;
// Public only for the command `tivisor`.
#[doc(hidden)]
pub mod received;
pub mod restore;
mod root_port;
pub mod rtc;
pub mod save;
pub mod saved;
// Public only for the command `tivisor`, whose own threads need lists too.
#[doc(hidden)]
pub mod seccomp;
pub mod serial;
pub mod smbios;
pub mod stop;
mod stop_time;
mod table_loader;
// Public only for the command `tivisor`.
#[doc(hidden)]
pub mod terminal;
pub mod topology;
// Public only for the command `tivisor`.
#[doc(hidden)]
pub mod uefi_variables;
pub mod vcpu;
pub mod vcpu_state;
pub mod vcpu_threads;
// No VM can use it yet. Public for the tests of the command `tivisor`, which will.
#[doc(hidden)]
pub mod vfio;
pub mod virtio;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        unused_imports,
        reason = "some parts are only for the disk and the NIC"
    )
)]
mod virtqueue;
pub mod vm;
pub mod vmgenid;

#[cfg(test)]
mod tests {
    use std::hint::black_box;

    /// `scripts/long-tests.sh` runs this first. An optimized build has these checks only if it
    /// is asked for each of them.
    #[test]
    #[ignore = "only for the long tests"]
    fn the_long_tests_check_overflows() {
        let is_checked = |calculate: fn()| std::panic::catch_unwind(calculate).is_err();
        assert!(is_checked(|| {
            black_box(black_box(255_u8) + black_box(1));
        }));
        assert!(is_checked(|| debug_assert!(black_box(false))));
    }
}
