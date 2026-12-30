//! Opens the files of a saved VM for the VMM (8.3).
//!
//! They have the memory of the guest. They belong to the operator, who has saved the VM, and the user of
//! the VMM cannot open them. The conditions make sure that only root and the operator can decide which
//! files these are.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;

use tivisor_common::open_file::status;

use crate::paths::Directory;
use crate::users::{User, with_effective};

/// The files, which are open only for reading.
pub(crate) struct Saved {
    pub(crate) ram: OwnedFd,
    pub(crate) state: OwnedFd,
}

impl Saved {
    /// Opens the files with the rights of the operator. So this gives nobody a file that the operator
    /// cannot read. The error is a message for the user.
    pub(crate) fn open(directory: &Path, operator: User) -> Result<Self, String> {
        with_effective(operator, || Self::open_as_operator(directory, operator.uid))
    }

    pub(crate) fn open_as_operator(path: &Path, operator: u32) -> Result<Self, String> {
        let failed = |e| {
            format!(
                "cannot use the saved VM in {path:?}: {e}. See \"Restoring a VM\" in docs/launcher.md"
            )
        };
        let directory = Directory::of_user(path, operator, "the operator").map_err(failed)?;
        let open = |name: &std::ffi::CStr| {
            let shown = name.to_string_lossy();
            let file = directory.open(name);
            let file = file.map_err(|e| {
                failed(match e.raw_os_error() {
                    Some(libc::ELOOP) => format!("the file {shown:?} is a symbolic link"),
                    _ => format!("the file {shown:?}: {e}"),
                })
            })?;
            let status = status(&file).map_err(|e: io::Error| failed(e.to_string()))?;
            check_file(&status, operator)
                .map_err(|problem| failed(format!("the file {shown:?} {problem}")))?;
            Ok::<_, String>(file)
        };
        Ok(Self {
            ram: open(c"ram")?,
            state: open(c"state")?,
        })
    }

    /// The arguments of `tivisor restore`.
    pub(crate) fn arguments(&self) -> [String; 2] {
        let (ram, state) = (self.ram.as_raw_fd(), self.state.as_raw_fd());
        [
            "--saved-with".into(),
            format!("ram-fd={ram},state-fd={state}"),
        ]
    }
}

/// Looks at the open file, so nobody can replace it after that. The error continues a sentence.
fn check_file(status: &libc::stat, operator: u32) -> Result<(), String> {
    if status.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err("is not a regular file".into());
    }
    if status.st_uid != operator {
        return Err(format!(
            "belongs to the user {}, and not to the operator ({operator})",
            status.st_uid
        ));
    }
    match status.st_mode & 0o022 {
        0 => Ok(()),
        _ => Err("can be changed by other users".into()),
    }
}
