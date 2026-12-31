//! The VMs of `tivisor@.service`.

// The same tests for another kind of VMs, which differ in these constants.
#[allow(clippy::duplicate_mod)]
#[path = "commands.rs"]
mod commands;

const KEEPS_VARIABLES: bool = false;
const NORMAL: &str = "tivisor@vm1";
const RESTORE: &str = "tivisor-restore@vm1";
/// All users of the VM.
const USERS: &[&str] = &["tivisor-vm1"];
/// Who controls the VM.
const OPERATOR: &str = "tivisor-vm1";
const DISK: &str = "disk.raw";
/// What a save calls before `tivisor save`.
const EXTRA_CALLS: u32 = 0;
