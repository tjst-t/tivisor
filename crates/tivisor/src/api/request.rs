//! What a request means, and the reply to it.

use std::time::Duration;

use super::console::KEPT;
use super::device_jobs::{MAX_KEPT, MAX_LISTED};
use super::jobs::{self, Detail, Job};
use super::operation::{Failure, NotReady, Operation};
use super::save;
use super::server::MAX_LASTING;
use super::status::{Status, Summary, write_blockers};
use crate::json::{
    InvalidParameter, Limits, Members, ObjectWriter, TooLong, read_message, write_message,
};
use crate::machine::LateAnswer;
use crate::machine::PauseReasons;
use crate::save::SavedMoment;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The interface that every Varlink service has.
const SERVICE: &str = "org.varlink.service";

/// The interface of the VM.
pub(super) const VM: &str = "io.github.tjst-t.tivisor.vm0";

/// Its methods that are implemented, which is also the list of the features.
const METHODS: [(&str, Question); 13] = [
    ("GetCapabilities", Question::Capabilities),
    ("GetStatus", Question::Status),
    ("Subscribe", Question::Subscribe { after: None }),
    ("Pause", Question::Pause { timeout: TIMEOUT }),
    (
        "Resume",
        Question::Resume {
            reasons: PauseReasons::OPERATOR,
            timeout: TIMEOUT,
        },
    ),
    ("PressPowerButton", Question::PressPowerButton),
    ("Reset", Question::Reset),
    (
        "Terminate",
        Question::Terminate {
            unchanged_since: None,
        },
    ),
    (
        "OpenConsole",
        Question::OpenConsole {
            recent_bytes: 0,
            take_over: false,
        },
    ),
    (
        "Save",
        Question::Save {
            state: 0,
            ram: 0,
            timeout: SAVE_TIMEOUT,
        },
    ),
    ("GetJob", Question::GetJob { number: 0 }),
    ("ListJobs", Question::ListJobs),
    ("CancelJob", Question::CancelJob { number: 0 }),
];

/// What came later than its method. The features of the process have these too, so that a client can
/// know whether it may use them.
const ADDITIONS: [&str; 6] = [
    "Resume.disk_error",
    "Terminate.unchanged_since",
    "Job.vm_unchanged",
    "Job.saved_id",
    "Job.disks_partly_recorded",
    "Status.uefi_variables",
];

/// How long an operation can take if the client does not say it.
pub(super) const TIMEOUT: Duration = Duration::from_secs(30);
/// The same for the stop of the VM during a save. The disks are flushed in this time too.
pub const SAVE_TIMEOUT: Duration = Duration::from_secs(60);
/// What the client can say, in milliseconds.
pub(super) const TIMEOUTS: std::ops::RangeInclusive<u64> = 1..=600_000;
/// The longest `request_id`.
const ID_LENGTH: usize = 64;
/// The interfaces and their definitions.
const INTERFACES: [(&str, &str); 2] = [
    (SERVICE, include_str!("org.varlink.service.varlink")),
    (
        VM,
        include_str!(
            "../../../../docs/spec/02-management-api/io.github.tjst-t.tivisor.vm0.varlink"
        ),
    ),
];

fn definition(interface: &str) -> Option<&'static str> {
    let mut interfaces = INTERFACES.iter();
    let (_, definition) = interfaces.find(|(name, _)| *name == interface)?;
    Some(definition)
}

/// Whether the definition of an interface has this method.
fn has_method(definition: &str, method: &str) -> bool {
    let mut lines = definition.lines();
    lines.any(|line| {
        let name = line.strip_prefix("method ").and_then(|l| l.split_once('('));
        name.is_some_and(|(name, _)| name == method)
    })
}

/// What happens after a request.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Answer {
    /// This is sent, with the NUL byte at its end.
    Reply(Vec<u8>),
    /// Only the thread that knows the VM can do this, and has the reply.
    Ask(Asked),
    /// The client does not want a reply.
    Nothing,
    /// The connection is closed without a reply.
    Close,
}

/// A method of the interface of the VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Question {
    Capabilities,
    Status,
    /// This is the only one with more than one reply.
    Subscribe {
        /// The events after the one with this number, or only new ones.
        after: Option<u64>,
    },
    Pause {
        timeout: Duration,
    },
    /// The VM only runs if it has no other reason to be paused.
    Resume {
        reasons: PauseReasons,
        timeout: Duration,
    },
    PressPowerButton,
    Reset,
    Terminate {
        /// Only if the VM has not continued since this job has saved it. 0 if there cannot be such
        /// a job.
        unchanged_since: Option<u64>,
    },
    /// The connection then belongs to the serial port, and has no further requests.
    OpenConsole {
        /// How much of the last output comes first.
        recent_bytes: u64,
        /// Another client loses the console.
        take_over: bool,
    },
    /// The reply comes when the job has begun.
    Save {
        /// The indices of the descriptors.
        state: u64,
        ram: u64,
        timeout: Duration,
    },
    GetJob {
        /// 0 if there cannot be such a job.
        number: u64,
    },
    ListJobs,
    CancelJob {
        number: u64,
    },
    /// Begins a job that does nothing by itself, for the tests. No method means this.
    #[cfg(test)]
    ChangeDevice {
        change: super::device_jobs::Change,
        /// The end of its name.
        device: u8,
        port: u8,
    },
}

/// The parameters that more than one method has.
#[derive(Debug, Default)]
struct Common {
    instance: Option<String>,
    request_id: Option<String>,
}

impl Question {
    /// Whether it does more than to read.
    pub(super) fn changes_vm(self) -> bool {
        match self {
            Self::Capabilities
            | Self::Status
            | Self::Subscribe { .. }
            | Self::OpenConsole { .. }
            | Self::GetJob { .. }
            | Self::ListJobs => false,
            Self::Pause { .. }
            | Self::Resume { .. }
            | Self::PressPowerButton
            | Self::Reset
            | Self::Terminate { .. }
            | Self::Save { .. }
            | Self::CancelJob { .. } => true,
            #[cfg(test)]
            Self::ChangeDevice { .. } => true,
        }
    }

    /// Whether it begins a job that adds or removes a device. These have their own limits, so that
    /// they cannot prevent anything else.
    pub(super) fn changes_devices(self) -> bool {
        #[cfg(test)]
        if let Self::ChangeDevice { .. } = self {
            return true;
        }
        false
    }

    /// Whether it means one process, so that the wrong one must not answer.
    pub(super) fn is_for_one_process(self) -> bool {
        match self {
            // Another process has other events and jobs with the same numbers.
            Self::Subscribe { after } => after.is_some(),
            Self::OpenConsole { .. } | Self::GetJob { .. } => true,
            _ => self.changes_vm(),
        }
    }

    /// Whether the connection is used for this until its client or the VM ends. There can only be
    /// some of these ([`MAX_LASTING`]).
    pub(super) fn is_lasting(self) -> bool {
        matches!(self, Self::Subscribe { .. } | Self::OpenConsole { .. })
    }

    /// Whether it is only possible in some states of the VM.
    pub(super) fn depends_on_state(self) -> bool {
        self.changes_vm() && !matches!(self, Self::Terminate { .. } | Self::CancelJob { .. })
    }

    /// Takes the parameters of the method.
    fn take_parameters(&mut self, parameters: &mut Members) -> Result<Common, InvalidParameter> {
        match self {
            Self::Capabilities | Self::Status | Self::ListJobs => return Ok(Common::default()),
            Self::Subscribe { after } => *after = parameters.optional("after")?,
            Self::Resume { reasons, timeout } => {
                take_reasons(reasons, parameters)?;
                take_timeout(timeout, parameters)?;
            }
            Self::Pause { timeout } => take_timeout(timeout, parameters)?,
            Self::OpenConsole {
                recent_bytes,
                take_over,
            } => {
                const NAME: &str = "recent_bytes";
                *recent_bytes = parameters.optional(NAME)?.unwrap_or_default();
                if *recent_bytes > KEPT as u64 {
                    return Err(InvalidParameter(NAME.into()));
                }
                *take_over = parameters.optional("take_over")?.unwrap_or_default();
            }
            Self::PressPowerButton | Self::Reset => {}
            Self::Terminate { unchanged_since } => {
                let id = parameters.optional::<String>("unchanged_since")?;
                *unchanged_since = id.map(|id| jobs::number(&id));
            }
            Self::Save {
                state,
                ram,
                timeout,
            } => {
                *state = parameters.required(save::STATE)?;
                *ram = parameters.required(save::RAM)?;
                take_timeout(timeout, parameters)?;
            }
            Self::GetJob { number } | Self::CancelJob { number } => {
                *number = jobs::number(&parameters.required::<String>("id")?);
            }
            #[cfg(test)]
            Self::ChangeDevice { .. } => unreachable!("no method means this"),
        }
        const ID: &str = "request_id";
        Ok(Common {
            // To end the VM twice is the same as once, and so is to cancel a job.
            request_id: match self {
                Self::Subscribe { .. }
                | Self::Terminate { .. }
                | Self::OpenConsole { .. }
                | Self::GetJob { .. }
                | Self::CancelJob { .. } => None,
                // It is the only way to find the job if the reply is lost.
                Self::Save { .. } => match take_request_id(ID, parameters)? {
                    None => return Err(InvalidParameter(ID.into())),
                    id => id,
                },
                _ => take_request_id(ID, parameters)?,
            },
            instance: parameters.optional("instance")?,
        })
    }
}

fn take_timeout(timeout: &mut Duration, parameters: &mut Members) -> Result<(), InvalidParameter> {
    const NAME: &str = "timeout_ms";
    if let Some(value) = parameters.optional(NAME)? {
        if !TIMEOUTS.contains(&value) {
            return Err(InvalidParameter(NAME.into()));
        }
        *timeout = Duration::from_millis(value);
    }
    Ok(())
}

/// Takes the reasons that end with a resume.
fn take_reasons(
    reasons: &mut PauseReasons,
    parameters: &mut Members,
) -> Result<(), InvalidParameter> {
    const NAME: &str = "reasons";
    let Some(names) = parameters.optional::<Vec<String>>(NAME)? else {
        return Ok(());
    };
    *reasons = PauseReasons::default();
    for name in &names {
        let reason = match &**name {
            "operator" => &mut reasons.operator,
            "disk_error" => &mut reasons.disk_error,
            _ => return Err(InvalidParameter(NAME.into())),
        };
        if std::mem::replace(reason, true) {
            return Err(InvalidParameter(NAME.into()));
        }
    }
    match reasons.is_empty() {
        true => Err(InvalidParameter(NAME.into())),
        false => Ok(()),
    }
}

fn take_request_id(
    name: &'static str,
    parameters: &mut Members,
) -> Result<Option<String>, InvalidParameter> {
    let id = parameters.optional::<String>(name)?;
    match id.as_deref().is_none_or(is_request_id) {
        true => Ok(id),
        false => Err(InvalidParameter(name.into())),
    }
}

/// Whether a client can use this as `request_id`.
pub(super) fn is_request_id(id: &str) -> bool {
    let is_possible = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte);
    (1..=ID_LENGTH).contains(&id.len()) && id.bytes().all(is_possible)
}

/// A request to the interface of the VM that is correct as far as it can be known without the VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Asked {
    pub(super) question: Question,
    /// The only process that may do it ([`Operator::instance`](super::Operator::instance)).
    pub(super) instance: Option<String>,
    /// The client can repeat the request with it, and that is not done twice.
    pub(super) request_id: Option<String>,
    /// How many descriptors came with it.
    pub(super) descriptors: usize,
    /// Also without a reply, it has to be done.
    pub(super) wants_reply: bool,
    /// Whether the connection may last, if [`Question::is_lasting`]. Only the server knows it.
    pub(super) has_room: bool,
}

/// Why the VM was not asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NotAsked {
    /// It is not certain that the client means this process.
    MissingInstance,
    /// The client means another process.
    OtherInstance,
    /// The client has seen an event that has not happened.
    UnknownEvent,
    /// Too many other connections last.
    NoRoom,
    /// The request has descriptors, but its method uses none.
    ExtraDescriptors,
    /// Another client has the console.
    ConsoleInUse,
}

impl Asked {
    /// Whether the client means another process than the one with this name.
    pub(super) fn is_for_other(&self, instance: &str) -> bool {
        self.instance.as_ref().is_some_and(|i| i != instance)
    }
}

#[derive(Debug)]
enum Request {
    GetInfo,
    GetInterfaceDescription(&'static str),
    OfVm(Asked),
}

/// Why nothing was done. All but the last are errors of `org.varlink.service`.
#[derive(Debug)]
enum Refusal {
    InterfaceNotFound(String),
    MethodNotFound(String),
    MethodNotImplemented(String),
    InvalidParameter(String),
    ExpectedMore,
    ExpectedUpgrade,
    Close,
}

impl From<InvalidParameter> for Refusal {
    fn from(InvalidParameter(name): InvalidParameter) -> Self {
        Self::InvalidParameter(name)
    }
}

impl Refusal {
    /// The name of the error, and its only parameter, if it has one.
    fn error(&self) -> Option<(&str, Option<(&str, &str)>)> {
        Some(match self {
            Self::InterfaceNotFound(name) => ("InterfaceNotFound", Some(("interface", name))),
            Self::MethodNotFound(name) => ("MethodNotFound", Some(("method", name))),
            Self::MethodNotImplemented(name) => ("MethodNotImplemented", Some(("method", name))),
            Self::InvalidParameter(name) => ("InvalidParameter", Some(("parameter", name))),
            Self::ExpectedMore => ("ExpectedMore", None),
            Self::ExpectedUpgrade => ("ExpectedUpgrade", None),
            Self::Close => return None,
        })
    }
}

/// Does what a message asks for, or tells who can. It comes without the NUL byte at its end.
///
/// `descriptors` is how many came with the message. Unless this returns [`Answer::Ask`], the caller
/// closes them.
pub(super) fn answer(message: &[u8], descriptors: usize) -> Answer {
    let Ok(message) = read_message(message, Limits::REQUEST) else {
        // Nobody knows what this was about, or where the next message begins.
        return Answer::Close;
    };
    let mut wants_reply = true;
    let request = message.read(|members| {
        // First, because it tells whether the client expects an error.
        let is_oneway = members.optional("oneway").map_err(|_| Refusal::Close)?;
        wants_reply = is_oneway != Some(true);
        let method: String = members.required("method")?;
        let Some((interface, name)) = method.rsplit_once('.') else {
            return Err(Refusal::InvalidParameter("method".into()));
        };
        // The rule for this interface is stricter than for the others (5.2). A client that uses
        // it needs nothing beyond Varlink, so the descriptors are a mistake.
        if descriptors > 0 && interface == SERVICE {
            return Err(Refusal::Close);
        }
        let wants_more = members.optional("more")? == Some(true);
        let wants_upgrade = members.optional("upgrade")? == Some(true);
        let is_console = interface == VM && name == "OpenConsole";
        if wants_upgrade && !is_console {
            return Err(Refusal::InvalidParameter("upgrade".into()));
        }
        // It is not clear what follows on the connection.
        if wants_upgrade && (wants_more || !wants_reply) {
            return Err(Refusal::Close);
        }
        if is_console && !wants_upgrade {
            return Err(Refusal::ExpectedUpgrade);
        }
        let Some(definition) = definition(interface) else {
            return Err(Refusal::InterfaceNotFound(interface.into()));
        };
        if interface == VM
            && let Some((_, question)) = METHODS.iter().find(|(method, _)| *method == name)
        {
            let mut question = *question;
            // The others give one reply, whatever the client wants.
            if matches!(question, Question::Subscribe { .. }) && !wants_more {
                return Err(Refusal::ExpectedMore);
            }
            let Common {
                instance,
                request_id,
            } = members.object("parameters", |parameters| {
                question.take_parameters(parameters)
            })?;
            return Ok(Request::OfVm(Asked {
                question,
                instance,
                request_id,
                descriptors,
                wants_reply,
                has_room: true,
            }));
        }
        // Before the parameters are looked at, because only the method tells what they can be.
        let take: fn(&mut Members) -> _ = match (interface, name) {
            (SERVICE, "GetInfo") => |_| Ok(Request::GetInfo),
            (SERVICE, "GetInterfaceDescription") => describe_interface,
            _ if has_method(definition, name) => return Err(Refusal::MethodNotImplemented(method)),
            _ => return Err(Refusal::MethodNotFound(method)),
        };
        members.object("parameters", take)
    });
    let reply = match request {
        Err(Refusal::Close) => return Answer::Close,
        Ok(Request::OfVm(asked)) if wants_reply || asked.question.changes_vm() => {
            return Answer::Ask(asked);
        }
        Ok(Request::OfVm(_)) => return Answer::Nothing,
        _ if !wants_reply => return Answer::Nothing,
        Err(refusal) => write_error(&refusal),
        Ok(Request::GetInfo) => write_reply(write_info),
        Ok(Request::GetInterfaceDescription(definition)) => {
            write_reply(|parameters| parameters.member("description").string(definition))
        }
    };
    // Each reply has a limit, and the tests check them.
    reply.map_or(Answer::Close, Answer::Reply)
}

fn describe_interface(parameters: &mut Members) -> Result<Request, Refusal> {
    let interface: String = parameters.required("interface")?;
    match definition(&interface) {
        Some(definition) => Ok(Request::GetInterfaceDescription(definition)),
        None => Err(Refusal::InterfaceNotFound(interface)),
    }
}

fn write_error(refusal: &Refusal) -> Result<Vec<u8>, TooLong> {
    write_message(|message| {
        if let Some((error, parameter)) = refusal.error() {
            let error = format!("{SERVICE}.{error}");
            message.member("error").string(&error);
            message.member("parameters").object(|parameters| {
                // This is a string of the request, so it is not longer than one can be there.
                if let Some((name, value)) = parameter {
                    parameters.member(name).string(value);
                }
            });
        }
    })
}

fn write_reply(write: impl FnOnce(&mut ObjectWriter<'_>)) -> Result<Vec<u8>, TooLong> {
    write_message(|message| message.member("parameters").object(write))
}

/// The reply of the thread that knows the VM. Those of `Subscribe` are not here, because they come
/// one after the other ([`Batch::write`](super::events::Batch::write)). Those of `Reset` and `OpenConsole` are
/// [`answer_reset`] and [`answer_console`], and those about jobs are [`answer_job`] and
/// [`answer_jobs`].
pub(super) fn answer_question(
    question: Question,
    instance: &str,
    status: &Status,
) -> Result<Vec<u8>, TooLong> {
    match question {
        Question::Capabilities => write_reply(|parameters| {
            parameters.member("version").string(VERSION);
            parameters.member("instance").string(instance);
            parameters.member("features").array(|features| {
                for name in METHODS.map(|(name, _)| name).into_iter().chain(ADDITIONS) {
                    features.element().string(name);
                }
            });
        }),
        Question::Status => write_reply(|parameters| {
            status.write(instance, parameters.member("status"));
        }),
        // The status is all that is known here.
        Question::Subscribe { .. }
        | Question::Reset
        | Question::OpenConsole { .. }
        | Question::Save { .. }
        | Question::GetJob { .. }
        | Question::ListJobs
        | Question::CancelJob { .. } => write_failure(&Failure::Internal, &status.summary()),
        #[cfg(test)]
        Question::ChangeDevice { .. } => write_failure(&Failure::Internal, &status.summary()),
        Question::Pause { .. }
        | Question::Resume { .. }
        | Question::PressPowerButton
        | Question::Terminate { .. } => write_reply(|parameters| {
            status.summary().write(parameters.member("summary"));
        }),
    }
}

/// The reply after a reset. `boot` is the VM to wait for, which was decided together with the reset.
/// The status is newer, so it can already have a higher number.
pub(super) fn answer_reset(summary: &Summary, boot: u64) -> Result<Vec<u8>, TooLong> {
    write_reply(|parameters| {
        summary.write(parameters.member("summary"));
        parameters.member("boot").integer(boot);
    })
}

/// The reply to everything about one job. `is_unchanged` is as for [`Job::write`].
pub(super) fn answer_job(
    job: &Job,
    is_unchanged: &dyn Fn(SavedMoment) -> bool,
) -> Result<Vec<u8>, TooLong> {
    write_reply(|parameters| job.write(is_unchanged, Detail::All, parameters.member("job")))
}

/// The reply with all jobs. If it is too long, each job only tells some of its disks.
pub(super) fn answer_jobs(
    jobs: &[Job],
    is_unchanged: &dyn Fn(SavedMoment) -> bool,
) -> Result<Vec<u8>, TooLong> {
    let write = |detail| {
        write_reply(|parameters| {
            parameters.member("jobs").array(|to| {
                for job in jobs {
                    job.write(is_unchanged, detail, to.element());
                }
            });
        })
    };
    write(Detail::List).or_else(|TooLong| write(Detail::ShortList))
}

/// The reply before the connection belongs to the serial port.
pub(super) fn answer_console(instance: &str, summary: &Summary) -> Result<Vec<u8>, TooLong> {
    write_reply(|parameters| {
        summary.write(parameters.member("summary"));
        parameters.member("instance").string(instance);
    })
}

/// The reply if the VM was not asked.
pub(super) fn write_refusal(
    refusal: NotAsked,
    instance: &str,
    summary: &Summary,
) -> Result<Vec<u8>, TooLong> {
    match refusal {
        NotAsked::OtherInstance => write_vm_error(
            "OtherInstance",
            summary,
            Retry::Never,
            "the request is for another process than this one",
            |parameters| parameters.member("instance").string(instance),
        ),
        NotAsked::MissingInstance => write_error(&Refusal::InvalidParameter("instance".into())),
        NotAsked::UnknownEvent => write_error(&Refusal::InvalidParameter("after".into())),
        NotAsked::NoRoom => write_vm_error(
            "TooManyConnections",
            summary,
            Retry::AfterChange,
            &format!(
                "{MAX_LASTING} other connections already wait for events or use the console, and \
                 the rest is left for short requests"
            ),
            |_| {},
        ),
        NotAsked::ConsoleInUse => write_vm_error(
            "ConsoleInUse",
            summary,
            Retry::AfterChange,
            "another client uses the console; with take_over, that one is closed",
            |_| {},
        ),
        NotAsked::ExtraDescriptors => write_vm_error(
            "DescriptorRejected",
            summary,
            Retry::Never,
            "this method uses no file descriptors",
            // Without a parameter, because there is none for it.
            |parameters| parameters.member("reason").string("extra"),
        ),
    }
}

/// The reply if the VM has not done what it was asked for. The state can be an older one if the
/// failure is [`Failure::Internal`].
pub(super) fn write_failure(failure: &Failure, summary: &Summary) -> Result<Vec<u8>, TooLong> {
    let write = |name, retry, text: &str| write_vm_error(name, summary, retry, text, |_| {});
    let write_vcpus = |parameters: &mut ObjectWriter<'_>, vcpus: &[u32]| {
        parameters.member("vcpus").array(|ids| {
            for id in vcpus {
                ids.element().integer(*id);
            }
        });
    };
    match failure {
        Failure::NotAllowed => {
            let mut text = format!("this is not possible while the VM is {}", summary.state);
            // Only a resume without this reason gets here.
            if summary.pause_reasons == PauseReasons::DISK_ERROR {
                text.push_str(
                    " because the host could not write to a disk. Correct the reason on the host, and then \
                     resume the VM for the reason disk_error, which tivisor resume --retry-disks does",
                );
            }
            write("NotAllowed", Retry::AfterChange, &text)
        }
        Failure::Busy(operation) => write_vm_error(
            "Busy",
            summary,
            Retry::AfterChange,
            "another operation is not finished yet",
            |parameters| {
                parameters.member("operation").string(operation.name());
                if let Some(job) = summary.job.filter(|_| *operation == Operation::Save) {
                    parameters.member("job").string(&jobs::name(job));
                }
            },
        ),
        Failure::Blocked(blockers) => write_vm_error(
            "OperationBlocked",
            summary,
            save::retry(blockers),
            &save::describe(blockers),
            |parameters| {
                let to = parameters.member("blockers");
                write_blockers(blockers, &summary.names, summary.job, to);
            },
        ),
        Failure::Rejected(rejection) => write_vm_error(
            "DescriptorRejected",
            summary,
            Retry::Never,
            &rejection.text,
            |parameters| {
                if let Some(parameter) = rejection.parameter {
                    parameters.member("parameter").string(parameter);
                }
                parameters.member("reason").string(rejection.reason);
            },
        ),
        Failure::JobNotFound => write("JobNotFound", Retry::Never, "there is no job with this ID"),
        Failure::Ending => write(
            "Ending",
            Retry::Never,
            "the VM is ending, and no other one follows",
        ),
        Failure::TimedOut(answer) => {
            let (waiting_for, vcpus, text) = match answer {
                LateAnswer::Vcpus(ids) => (
                    "vcpus",
                    &**ids,
                    "some vCPUs did not answer in time; the VM is as before",
                ),
                LateAnswer::ControlThread => (
                    "control_thread",
                    &[][..],
                    "a device did not answer in time; the VM is as before",
                ),
                LateAnswer::NextVm => (
                    "next_vm",
                    &[][..],
                    "the next VM did not start in time; the VM is as before",
                ),
            };
            write_vm_error("TimedOut", summary, Retry::Now, text, |parameters| {
                parameters.member("waiting_for").string(waiting_for);
                write_vcpus(parameters, vcpus);
                // Only a save waits for devices.
                parameters.member("devices").array(|_| {});
            })
        }
        Failure::ResumedLate(vcpus) => write_vm_error(
            "ResumedLate",
            summary,
            Retry::Never,
            "the VM continues, but some vCPUs, or the next VM after a reset, did not run in time",
            |parameters| write_vcpus(parameters, vcpus),
        ),
        Failure::ResumeInterrupted => write(
            "ResumeInterrupted",
            Retry::Never,
            "the VM had begun to continue, and then it ended or failed; its status tells more",
        ),
        Failure::ChangedSinceSave => write(
            "ChangedSinceSave",
            Retry::Never,
            "the VM was not ended: it has continued, was reset or has failed after this job, or the \
             job has not saved it",
        ),
        Failure::StartFailed => write(
            "StartFailed",
            Retry::Never,
            "the restored VM could not start; its status tells why",
        ),
        Failure::GuestNotReady(reason) => {
            let (reason, text) = match reason {
                NotReady::NotEnabled => (
                    "not_enabled",
                    "the guest does not react to the power button yet",
                ),
                NotReady::Resetting => ("resetting", "the VM is being reset"),
            };
            write_vm_error("GuestNotReady", summary, Retry::Now, text, |parameters| {
                parameters.member("reason").string(reason);
            })
        }
        Failure::RequestInProgress => write(
            "RequestInProgress",
            Retry::Now,
            "the first request with this request_id is not finished yet",
        ),
        Failure::RequestIdReused => write(
            "RequestIdReused",
            Retry::Never,
            "another request had this request_id",
        ),
        Failure::TooManyRequests => write(
            "TooManyRequests",
            Retry::AfterChange,
            "there were too many requests with a request_id, or too many jobs, in the last 10 \
             minutes; wait some minutes and try again",
        ),
        Failure::TooManyChanges(time) => write(
            "TooManyRequests",
            Retry::AfterChange,
            &format!(
                "{MAX_KEPT} requests to add or remove a device were made with a request_id, and their \
                 results are kept for 10 minutes. The next one is possible in about {} seconds. All \
                 other requests, such as those to pause, resume or save the VM, are still possible",
                // Rounded up, so that it is not too early.
                time.as_secs() + u64::from(time.subsec_nanos() > 0)
            ),
        ),
        Failure::TooManyRunningChanges => write(
            "TooManyRequests",
            Retry::AfterChange,
            &format!(
                "{MAX_LISTED} other devices are being added or removed. The next one is possible when \
                 one of these jobs has ended"
            ),
        ),
        Failure::PortInUse(job, change) => write_vm_error(
            "Busy",
            summary,
            Retry::AfterChange,
            "another job already adds or removes the device in this port",
            |parameters| {
                parameters.member("operation").string(change.name());
                parameters.member("job").string(&jobs::name(*job));
            },
        ),
        Failure::Internal => write(
            "Internal",
            Retry::Never,
            "TiVisor has a defect; its messages tell more",
        ),
    }
}

/// Whether another attempt can work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Retry {
    Now,
    AfterChange,
    Never,
}

impl Retry {
    /// The name in the API.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Now => "now",
            Self::AfterChange => "after_change",
            Self::Never => "never",
        }
    }
}

/// Writes an error of the interface of the VM. `write` adds what only this error has.
fn write_vm_error(
    name: &str,
    summary: &Summary,
    retry: Retry,
    text: &str,
    write: impl FnOnce(&mut ObjectWriter<'_>),
) -> Result<Vec<u8>, TooLong> {
    write_message(|message| {
        message.member("error").string(&format!("{VM}.{name}"));
        message.member("parameters").object(|parameters| {
            summary.write(parameters.member("summary"));
            parameters.member("retry").string(retry.name());
            parameters.member("message").string(text);
            write(parameters);
        });
    })
}

fn write_info(parameters: &mut ObjectWriter<'_>) {
    for (name, value) in [
        ("vendor", "TiVisor"),
        ("product", "TiVisor"),
        ("version", VERSION),
        ("url", "https://github.com/tjst-t/tivisor"),
    ] {
        parameters.member(name).string(value);
    }
    parameters.member("interfaces").array(|interfaces| {
        for (name, _) in INTERFACES {
            interfaces.element().string(name);
        }
    });
}
