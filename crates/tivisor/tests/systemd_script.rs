//! `examples/systemd/tivisor-vm`, with programs that imitate systemd and `tivisor`.
//!
//! No KVM, no root and no systemd are needed. `scripts/systemd-tests.sh` runs the same script with
//! the real ones, but cannot stop it at each point.
//!
//! The imitated guest changes its disk whenever it runs: the file `disk` has the number of the last
//! change. Saved data have the number of the save. If a restore uses data with another number, the
//! file `corrupted` appears, as a real guest would lose its file systems.
//!
//! There are two kinds of VMs, and nearly all tests are the same for both.

#[path = "common/directory.rs"]
mod directory;
#[path = "systemd_script/plain.rs"]
mod plain;
#[path = "systemd_script/with_variables.rs"]
mod with_variables;
