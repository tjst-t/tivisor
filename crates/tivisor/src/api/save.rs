//! What `Save` needs besides the save itself: the check of the two files, and the result for the job.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

use tivisor_common::open_file;

use super::jobs::{Ended, JobError};
use super::request::Retry;
use crate::blockers::{Blocker, Code, Kind, Operation};
use crate::devices::NotStopped;
use crate::machine::OperationError;
use crate::save::{Progress, SaveError, SaveFiles, Saved};
use crate::saved::{RamFileError, SavedStateError};
use crate::seccomp::{Allowed, Argument};

/// The parameters with the descriptors.
pub(super) const STATE: &str = "state_descriptor";
pub(super) const RAM: &str = "ram_descriptor";

/// Why a descriptor cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Rejection {
    /// `None` if none belongs to it.
    pub(super) parameter: Option<&'static str>,
    pub(super) reason: &'static str,
    pub(super) text: String,
}

/// Which system calls a save needs, for the list of the thread and that of the process: to check the
/// files, to write them, to find the used parts of the RAM, and to read the clock of the VM.
pub(super) fn add_calls(allowed: &mut Allowed) {
    allowed.add(libc::SYS_fcntl, [Argument::Is(1, libc::F_GETFL as u32)]);
    for call in [
        libc::SYS_fstat,
        libc::SYS_ftruncate,
        libc::SYS_pwrite64,
        libc::SYS_fsync,
        libc::SYS_lseek,
        libc::SYS_pread64,
    ] {
        allowed.add(call, []);
    }
    allowed.add_operation(0x8030_ae7c); // KVM_GET_CLOCK
}

/// Checks that the indices of a request fit to the number of descriptors that came with it.
pub(super) fn check_indices(state: u64, ram: u64, count: usize) -> Result<(), Rejection> {
    let reject = |parameter, reason, text: &str| {
        Err(Rejection {
            parameter,
            reason,
            text: text.into(),
        })
    };
    for (parameter, index) in [(STATE, state), (RAM, ram)] {
        if index >= count as u64 {
            let text = "there is no descriptor with this index";
            return reject(Some(parameter), "missing", text);
        }
    }
    if state == ram {
        let text = "the state and the RAM need two different files";
        return reject(Some(RAM), "same_file", text);
    }
    if count > 2 {
        let text = "there are more descriptors than parameters for them";
        return reject(None, "extra", text);
    }
    Ok(())
}

/// Checks both files. This can take as long as their file system wants. Whoever has sent them can
/// still change them later, but then only the saved data are wrong.
pub(super) fn check(files: &SaveFiles<'_>) -> Result<(), Rejection> {
    let state = check_one(STATE, files.state)?;
    let ram = check_one(RAM, files.ram)?;
    if state == ram {
        return Err(Rejection {
            parameter: Some(RAM),
            reason: "same_file",
            text: "the state and the RAM need two different files".into(),
        });
    }
    Ok(())
}

/// Returns what identifies the file.
fn check_one(parameter: &'static str, file: &File) -> Result<(u64, u64), Rejection> {
    let reject = |reason, text: String| Rejection {
        parameter: Some(parameter),
        reason,
        text,
    };
    const NOT_REGULAR: &str = "not_a_regular_file";
    let status = open_file::status(file)
        .map_err(|e| reject(NOT_REGULAR, format!("the host does not describe it: {e}")))?;
    if status.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(reject(NOT_REGULAR, "this is not a regular file".into()));
    }
    // SAFETY: this only reads the flags of an open descriptor.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        let text = format!(
            "the host does not tell its flags: {}",
            io::Error::last_os_error()
        );
        return Err(reject("wrong_access", text));
    }
    let is_writable = matches!(flags & libc::O_ACCMODE, libc::O_WRONLY | libc::O_RDWR);
    for (is_wrong, reason, text) in [
        (
            !is_writable || flags & libc::O_PATH != 0,
            "wrong_access",
            "it is not open for writing",
        ),
        (
            flags & libc::O_APPEND != 0,
            "append",
            "it is open for appending (O_APPEND)",
        ),
        (
            flags & libc::O_DIRECT != 0,
            "direct",
            "it is open for direct I/O (O_DIRECT)",
        ),
        (
            status.st_size != 0,
            "not_empty",
            "it is not empty; nothing was changed in it",
        ),
    ] {
        if is_wrong {
            return Err(reject(reason, text.into()));
        }
    }
    Ok(open_file::identity(&status))
}

/// Whether another attempt can work, although all of these prevent a save.
pub(super) fn retry(blockers: &[Blocker]) -> Retry {
    let stays = |b: &Blocker| b.code.kind() == Kind::Configuration;
    match blockers.iter().any(stays) {
        true => Retry::Never,
        false => Retry::AfterChange,
    }
}

/// Those that prevent a save. If something else is in progress, this includes that, also if the VM
/// does not know it yet.
pub(super) fn reasons(blockers: &[Blocker], is_busy: bool) -> Vec<Blocker> {
    let prevents = |b: &&Blocker| b.code.operations().contains(&Operation::Save);
    let mut reasons: Vec<_> = blockers.iter().filter(prevents).copied().collect();
    if is_busy && !reasons.iter().any(|b| b.code == Code::Busy) {
        reasons.push(Blocker {
            code: Code::Busy,
            slot: None,
            since: None,
        });
    }
    reasons
}

/// What a human should know about these reasons.
pub(super) fn describe(blockers: &[Blocker]) -> String {
    SaveError::Blocked(blockers.to_vec()).to_string()
}

/// What the job tells about a save that has panicked. If the VM was saved before that, the files can
/// be the only data of the guest, and nobody may believe that they are useless.
pub(super) fn panicked(progress: &Progress) -> Ended {
    match progress.close() {
        Some(success) => success.into(),
        // The panic hook tells the reason.
        None => Ended::Failed(JobError::new(
            "Internal",
            Retry::Never,
            "TiVisor has a defect; its messages tell more",
        )),
    }
}

/// What the job tells about a save. `is_canceled` means that a client has asked for its end.
pub(super) fn ended(result: Result<Saved, SaveError>, is_canceled: bool) -> Ended {
    let error = match result {
        Ok(saved) => {
            return Ended::Succeeded {
                disks_not_flushed: saved.disks_not_flushed,
                disks_partly_recorded: saved.disks_partly_recorded,
                moment: saved.moment,
                id: saved.id,
            };
        }
        Err(error) => error,
    };
    match &error {
        // Whatever else has happened, the client did not want the data.
        SaveError::Canceled
        | SaveError::Reset
        | SaveError::Operation(OperationError::Ended | OperationError::Canceled)
            if is_canceled =>
        {
            return Ended::Canceled(JobError::canceled());
        }
        SaveError::Reset => {
            let error = JobError::new("Reset", Retry::Now, error.to_string());
            return Ended::Canceled(error);
        }
        // Without a client that wants this, only a signal does it.
        SaveError::Canceled
        | SaveError::Operation(OperationError::Ended | OperationError::Canceled) => {
            return Ended::Canceled(JobError::ending());
        }
        _ => {}
    }
    let text = error.to_string();
    let new = |code, retry| JobError::new(code, retry, &*text);
    Ended::Failed(match error {
        SaveError::Blocked(blockers) => JobError {
            blockers: blockers.clone(),
            ..new("OperationBlocked", retry(&blockers))
        },
        SaveError::SameFile => new("DescriptorRejected", Retry::Never),
        SaveError::Operation(OperationError::TimedOut(_)) => new("TimedOut", Retry::Now),
        SaveError::Operation(OperationError::Busy | OperationError::NotAllowed(_)) => {
            new("NotAllowed", Retry::AfterChange)
        }
        SaveError::Devices(NotStopped::Unfinished(devices)) => JobError {
            slot: devices.first().map(|device| device.slot),
            ..new("TimedOut", Retry::Now)
        },
        SaveError::Flush { slot, .. } => JobError {
            slot: Some(slot),
            ..new("DiskNotFlushed", Retry::AfterChange)
        },
        SaveError::File(_)
        | SaveError::State(SavedStateError::Io(_))
        | SaveError::Ram(RamFileError::Io(_) | RamFileError::Length { .. }) => {
            new("FileNotWritten", Retry::AfterChange)
        }
        _ => JobError::new(
            "Internal",
            Retry::Never,
            "the state of the VM could not be saved; the messages of TiVisor tell more",
        ),
    })
}
