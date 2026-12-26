//! What a request means, and the reply to it.

use super::events::Events;
use super::status::{Status, Summary};
use crate::json::{
    InvalidParameter, Limits, Members, ObjectWriter, TooLong, read_message, write_message,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The interface that every Varlink service has.
const SERVICE: &str = "org.varlink.service";

/// The interface of the VM.
pub(super) const VM: &str = "io.github.tjst-t.tivisor.vm0";

/// Its methods that are implemented, which is also the list of the features.
const METHODS: [(&str, Question); 4] = [
    ("GetCapabilities", Question::Capabilities),
    ("GetStatus", Question::Status),
    ("Subscribe", Question::Subscribe { after: None }),
    ("Terminate", Question::Terminate),
];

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
    Terminate,
}

impl Question {
    /// Whether it does more than to read.
    fn changes_vm(self) -> bool {
        match self {
            Self::Capabilities | Self::Status | Self::Subscribe { .. } => false,
            Self::Terminate => true,
        }
    }

    /// Takes the parameters of the method. Returns the only process that may do it.
    fn take_parameters(
        &mut self,
        parameters: &mut Members,
    ) -> Result<Option<String>, InvalidParameter> {
        match self {
            Self::Capabilities | Self::Status => return Ok(None),
            Self::Subscribe { after } => *after = parameters.optional("after")?,
            Self::Terminate => {}
        }
        parameters.optional("instance")
    }
}

/// A request to the interface of the VM that is correct as far as it can be known without the VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Asked {
    pub(super) question: Question,
    /// The only process that may do it ([`Operator::instance`](super::Operator::instance)).
    pub(super) instance: Option<String>,
    /// It came with descriptors.
    pub(super) has_descriptors: bool,
    /// Also without a reply, it has to be done.
    pub(super) wants_reply: bool,
}

/// Why the VM was not asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NotAsked {
    /// The client means another process.
    OtherInstance,
    /// The client has seen an event that has not happened.
    UnknownEvent,
    /// The request has descriptors, but its method uses none.
    ExtraDescriptors,
}

impl Asked {
    /// Whether it must not be done by the process with this name and these events. The order is that
    /// of 6.4.
    pub(super) fn refusal(&self, instance: &str, events: &Events) -> Option<NotAsked> {
        if self.instance.as_ref().is_some_and(|i| i != instance) {
            return Some(NotAsked::OtherInstance);
        }
        if let Question::Subscribe { after } = self.question
            && events.begin(after).is_none()
        {
            return Some(NotAsked::UnknownEvent);
        }
        self.has_descriptors.then_some(NotAsked::ExtraDescriptors)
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
            Self::Close => return None,
        })
    }
}

/// Does what a message asks for, or tells who can. It comes without the NUL byte at its end.
///
/// The caller closes the descriptors that came with the message, because no method uses any.
pub(super) fn answer(message: &[u8], has_descriptors: bool) -> Answer {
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
        if has_descriptors && interface == SERVICE {
            return Err(Refusal::Close);
        }
        let wants_more = members.optional("more")? == Some(true);
        if members.optional("upgrade")? == Some(true) {
            return Err(Refusal::InvalidParameter("upgrade".into()));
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
            let instance = members.object("parameters", |parameters| {
                question.take_parameters(parameters)
            })?;
            return Ok(Request::OfVm(Asked {
                question,
                instance,
                has_descriptors,
                wants_reply,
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
/// one after the other ([`Batch::write`](super::events::Batch::write)).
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
                for (name, _) in METHODS {
                    features.element().string(name);
                }
            });
        }),
        Question::Status => write_reply(|parameters| {
            status.write(instance, parameters.member("status"));
        }),
        // The status is all that is known here.
        Question::Subscribe { .. } => write_internal_error(&status.summary()),
        Question::Terminate => write_reply(|parameters| {
            status.summary().write(parameters.member("summary"));
        }),
    }
}

/// The reply if the VM was not asked because of [`Asked::refusal`].
pub(super) fn write_refusal(
    refusal: NotAsked,
    instance: &str,
    status: &Status,
) -> Result<Vec<u8>, TooLong> {
    let summary = status.summary();
    match refusal {
        NotAsked::OtherInstance => write_vm_error(
            "OtherInstance",
            &summary,
            "the request is for another process than this one",
            |parameters| parameters.member("instance").string(instance),
        ),
        NotAsked::UnknownEvent => write_error(&Refusal::InvalidParameter("after".into())),
        NotAsked::ExtraDescriptors => write_vm_error(
            "DescriptorRejected",
            &summary,
            "this method uses no file descriptors",
            // Without a parameter, because there is none for it.
            |parameters| parameters.member("reason").string("extra"),
        ),
    }
}

/// The reply if something has gone wrong in this process. The state can be an older one.
pub(super) fn write_internal_error(summary: &Summary) -> Result<Vec<u8>, TooLong> {
    let message = "TiVisor has a defect; its messages tell more";
    write_vm_error("Internal", summary, message, |_| {})
}

/// Writes an error that no other attempt can avoid. `write` adds what only this error has.
fn write_vm_error(
    name: &str,
    summary: &Summary,
    text: &str,
    write: impl FnOnce(&mut ObjectWriter<'_>),
) -> Result<Vec<u8>, TooLong> {
    write_message(|message| {
        message.member("error").string(&format!("{VM}.{name}"));
        message.member("parameters").object(|parameters| {
            summary.write(parameters.member("summary"));
            parameters.member("retry").string("never");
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
