//! What a command needs to save a VM: the job, and whether the VM is still there after it.

use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use super::{ClientError, Identity, TIMEOUT, call, printable, read_reply, send_with, terminate};
use crate::api::request::{TIMEOUTS, VM};
use crate::json::{InvalidParameter, Members, ObjectWriter};

/// How a job goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    /// It has no result yet.
    Running,
    /// The files are complete.
    Succeeded,
    /// [`Job::error`] tells why.
    Failed,
    /// Also by a reset or the end of the VM.
    Canceled,
}

/// A job of the VMM, as it was at the last reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    id: String,
    /// Whether it still runs, or how it has ended.
    pub state: JobState,
    /// How much of the RAM needs no more work.
    pub done_bytes: u64,
    /// All of the RAM.
    pub total_bytes: u64,
    /// Whether the VM has done nothing since it was saved. `None` if the VMM does not tell it, and
    /// before a success.
    pub vm_unchanged: Option<bool>,
    /// The ID of the saved data, as `tivisor saved show` prints it. `None` if the VMM does not tell
    /// it, and before a success. It says nothing about the files.
    pub saved_id: Option<String>,
    /// The disks that can lack data, for a human.
    pub disks_not_flushed: Vec<String>,
    /// The disks of which too little was recorded to recognize them well, for a human. Empty if the
    /// VMM does not tell it.
    pub disks_partly_recorded: Vec<PartlyRecorded>,
    /// Why it has failed or was canceled, for a human.
    pub error: Option<String>,
}

/// How much a saved VM knows about the content of a disk, if that is less than planned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartlyRecorded {
    /// Its name.
    pub disk: String,
    /// How many blocks were recorded.
    pub recorded: u64,
    /// How many were planned.
    pub chosen: u64,
}

/// What a VMM does now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Current {
    /// The process.
    pub instance: String,
    pub(super) state: String,
    pub(super) activity: Option<String>,
    has_error: bool,
}

impl Current {
    /// Whether the guest stands still, and nothing is about to change that. A VM that has just failed can
    /// look the same, except for the error.
    pub fn is_paused(&self) -> bool {
        self.state == "paused" && self.activity.is_none() && !self.has_error
    }

    /// Whether no operation is in progress.
    pub fn is_idle(&self) -> bool {
        self.activity.is_none()
    }

    /// Whether the end is decided, so that no guest continues in this process any more. If it ends
    /// because of an error, this is not certain: after a panic, a resume can still go on for a moment.
    pub fn is_at_its_end(&self) -> bool {
        let is_end = self.state == "ended" || self.activity.as_deref() == Some("ending");
        is_end && !self.has_error
    }

    /// Whether the VM has ended or is about to, and no other one follows in this process.
    pub fn is_ending(&self) -> bool {
        let is_end = |activity: &str| matches!(activity, "ending" | "shutting_down");
        self.state == "ended" || self.activity.as_deref().is_some_and(is_end)
    }
}

/// How long the VMM may take to stop the VM and to flush its disks.
pub fn is_save_timeout(timeout: Duration) -> bool {
    u64::try_from(timeout.as_millis()).is_ok_and(|ms| TIMEOUTS.contains(&ms))
}

/// Asks the VMM with this socket what it does.
pub fn current(socket: &Path) -> Result<Current, ClientError> {
    current_within(socket, TIMEOUT)
}

pub(super) fn current_within(socket: &Path, timeout: Duration) -> Result<Current, ClientError> {
    let reply = call(socket, "GetStatus", |_| {}, timeout)?;
    read_reply(&reply, |parameters| {
        parameters.object("status", |status| {
            let instance: String = status.required("instance")?;
            // It gets into messages for the terminal.
            if !Identity::is_valid(&instance) {
                return Err(InvalidParameter("instance".into()));
            }
            let has_error = status.optional::<String>("error")?.is_some();
            status.object("summary", |summary| {
                Ok(Current {
                    instance,
                    state: summary.required("state")?,
                    activity: summary.optional("activity")?,
                    has_error,
                })
            })
        })
    })
}

/// Begins to save the VM to these new, empty files. If this was done with the same identity before,
/// it returns that job and does not use the files.
pub fn save(
    socket: &Path,
    identity: &Identity,
    state: BorrowedFd<'_>,
    ram: BorrowedFd<'_>,
    timeout: Duration,
) -> Result<Job, ClientError> {
    let write = |message: &mut ObjectWriter<'_>| {
        message.member("parameters").object(|parameters| {
            parameters.member("state_descriptor").integer(0_u32);
            parameters.member("ram_descriptor").integer(1_u32);
            let timeout = timeout.as_millis() as u64;
            parameters.member("timeout_ms").integer(timeout);
            parameters.member("request_id").string(&identity.request_id);
            parameters.member("instance").string(&identity.instance);
        });
    };
    let files = [state.as_raw_fd(), ram.as_raw_fd()];
    let deadline = Instant::now() + TIMEOUT;
    let mut replies = send_with(socket, "Save", write, deadline, |stream, request| {
        // All descriptors have to come with the first byte.
        let sent = send_descriptors(stream, request, files)?;
        stream.write_all(&request[sent..])
    })?;
    read_reply(&replies.first(deadline)?, read_job)
}

/// Asks for the job of [`save`].
pub fn job(socket: &Path, instance: &str, job: &Job) -> Result<Job, ClientError> {
    ask(socket, "GetJob", instance, job)
}

/// Asks to end it. It can still succeed after that.
pub fn cancel(socket: &Path, instance: &str, job: &Job) -> Result<Job, ClientError> {
    ask(socket, "CancelJob", instance, job)
}

/// Asks for the end of the VM that this job has saved, and of its process. If the VM has continued
/// since then, it is not ended, and the error is [`ClientError::is_changed_since_save`].
pub fn terminate_saved(socket: &Path, instance: &str, job: &Job) -> Result<(), ClientError> {
    terminate(socket, Some(instance), Some(&job.id))
}

fn ask(socket: &Path, method: &str, instance: &str, job: &Job) -> Result<Job, ClientError> {
    let write = |message: &mut ObjectWriter<'_>| {
        message.member("parameters").object(|parameters| {
            parameters.member("id").string(&job.id);
            parameters.member("instance").string(instance);
        });
    };
    read_reply(&call(socket, method, write, TIMEOUT)?, read_job)
}

impl Job {
    /// For [`terminate`]. It only has characters that need no quotes.
    pub fn id(&self) -> &str {
        &self.id
    }
}

impl ClientError {
    /// Whether the process that was asked before does not exist any more, or does not know the job.
    pub fn is_other_process(&self) -> bool {
        match self {
            Self::NotSent(e) => matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ),
            Self::Refused(_) => ["OtherInstance", "JobNotFound"]
                .iter()
                .any(|name| self.is_refusal(name)),
            Self::Unknown(_) | Self::Incomplete(_) => false,
        }
    }

    /// Whether the VM is not in the state any more that was saved.
    pub fn is_changed_since_save(&self) -> bool {
        self.is_refusal("ChangedSinceSave")
    }

    /// Whether the process of the VM does not know the job (any more).
    pub fn is_job_not_found(&self) -> bool {
        self.is_refusal("JobNotFound")
    }

    /// Whether another process has the socket now.
    pub fn is_other_instance(&self) -> bool {
        self.is_refusal("OtherInstance")
    }

    fn is_refusal(&self, name: &str) -> bool {
        matches!(self, Self::Refused(text) if text.starts_with(&format!("{VM}.{name}:")))
    }
}

fn is_saved_id(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

fn read_job(parameters: &mut Members) -> Result<Job, InvalidParameter> {
    parameters.object("job", |job| {
        let state = match job.required::<String>("state")?.as_str() {
            "running" => JobState::Running,
            "succeeded" => JobState::Succeeded,
            "failed" => JobState::Failed,
            "canceled" => JobState::Canceled,
            _ => return Err(InvalidParameter("state".into())),
        };
        let disks: Vec<String> = job.required("disks_not_flushed")?;
        let partly_recorded = job.optional_objects("disks_partly_recorded", |disk| {
            Ok::<_, InvalidParameter>(PartlyRecorded {
                disk: printable(&disk.required::<String>("disk")?),
                recorded: disk.required("recorded")?,
                chosen: disk.required("chosen")?,
            })
        })?;
        let describe = |error: &mut Members| {
            let [code, message] = ["code", "message"].map(|name| error.required::<String>(name));
            let mut text = format!("{}: {}", printable(&code?), printable(&message?));
            if let Some(device) = error.optional::<String>("device")? {
                let _ = write!(text, " ({})", printable(&device));
            }
            Ok::<_, InvalidParameter>(text)
        };
        // It gets into a command for the user.
        let id: String = job.required("id")?;
        if !Identity::is_valid(&id) {
            return Err(InvalidParameter("id".into()));
        }
        Ok(Job {
            id,
            state,
            done_bytes: job.required("done_bytes")?,
            total_bytes: job.required("total_bytes")?,
            vm_unchanged: job.optional("vm_unchanged")?,
            // It is only shown. So an unusable one must not hide that the VM was saved.
            saved_id: job
                .optional::<String>("saved_id")
                .unwrap_or_default()
                .filter(|id| is_saved_id(id)),
            disks_not_flushed: disks.iter().map(|disk| printable(disk)).collect(),
            disks_partly_recorded: partly_recorded.unwrap_or_default(),
            error: match state {
                JobState::Failed | JobState::Canceled => Some(job.object("error", describe)?),
                JobState::Running | JobState::Succeeded => None,
            },
        })
    })
}

/// Sends data together with both descriptors. Returns how much of the data was sent.
fn send_descriptors(
    socket: &UnixStream,
    data: &[u8],
    descriptors: [RawFd; 2],
) -> io::Result<usize> {
    const SIZE: u32 = size_of::<[RawFd; 2]>() as u32;
    // SAFETY: these only calculate.
    const SPACE: usize = unsafe { libc::CMSG_SPACE(SIZE) } as usize;
    // As numbers of 64 bits, because a control message has to be aligned like them.
    let mut control = [0_u64; SPACE.div_ceil(8)];
    let mut data = libc::iovec {
        iov_base: data.as_ptr().cast_mut().cast(),
        iov_len: data.len(),
    };
    // SAFETY: all fields can be zero.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut data;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = SPACE as _;
    // SAFETY: there is room for one control message with these descriptors.
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(SIZE) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(header).cast(), descriptors);
    }
    loop {
        // SAFETY: the message points to buffers with the given lengths, which outlive the call.
        let sent = unsafe { libc::sendmsg(socket.as_raw_fd(), &message, libc::MSG_NOSIGNAL) };
        if let Ok(sent) = usize::try_from(sent) {
            return Ok(sent);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}
