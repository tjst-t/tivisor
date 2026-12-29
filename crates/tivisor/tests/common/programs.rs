//! The two versions of `tivisor` for a VM that is saved by one and restored by the other.
//!
//! `scripts/release-compat.sh` sets these variables. Without them, both are the program of this build.

use std::env;
use std::path::PathBuf;
use std::process::Command;

/// Starts and saves the first VM.
const OLD: &str = "TIVISOR_OLD_PROGRAM";
/// Restores that VM, and does everything after it.
const NEW: &str = "TIVISOR_NEW_PROGRAM";

/// The program for the VM after this many moves.
pub fn of_move(number: u32) -> PathBuf {
    let variable = if number == 0 { OLD } else { NEW };
    let default = || env!("CARGO_BIN_EXE_tivisor").into();
    env::var_os(variable).map_or_else(default, PathBuf::from)
}

/// What [`of_move`] prints as its version.
pub fn version(number: u32) -> String {
    let output = Command::new(of_move(number))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let version = String::from_utf8(output.stdout).unwrap();
    version.trim_end().into()
}

/// The version and the path of [`of_move`].
pub fn describe(number: u32) -> String {
    format!("{} ({})", version(number), of_move(number).display())
}
