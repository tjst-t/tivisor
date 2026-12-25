//! What a request means, and the reply to it.

use crate::json::{
    InvalidParameter, Limits, Members, ObjectWriter, TooLong, read_message, write_message,
};

/// The interface that every Varlink service has.
const SERVICE: &str = "org.varlink.service";

/// The interfaces and their definitions.
const INTERFACES: [(&str, &str); 2] = [
    (SERVICE, include_str!("org.varlink.service.varlink")),
    (
        "io.github.tjst-t.tivisor.vm0",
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
    /// The client does not want a reply.
    Nothing,
    /// The connection is closed without a reply.
    Close,
}

#[derive(Debug)]
enum Request {
    GetInfo,
    GetInterfaceDescription(&'static str),
}

/// Why nothing was done. All but the last are errors of `org.varlink.service`.
#[derive(Debug)]
enum Refusal {
    InterfaceNotFound(String),
    MethodNotFound(String),
    MethodNotImplemented(String),
    InvalidParameter(String),
    Close,
}

impl From<InvalidParameter> for Refusal {
    fn from(InvalidParameter(name): InvalidParameter) -> Self {
        Self::InvalidParameter(name)
    }
}

impl Refusal {
    /// The name of the error, and its only parameter.
    fn error(&self) -> Option<(&str, &str, &str)> {
        Some(match self {
            Self::InterfaceNotFound(name) => ("InterfaceNotFound", "interface", name),
            Self::MethodNotFound(name) => ("MethodNotFound", "method", name),
            Self::MethodNotImplemented(name) => ("MethodNotImplemented", "method", name),
            Self::InvalidParameter(name) => ("InvalidParameter", "parameter", name),
            Self::Close => return None,
        })
    }
}

/// Does what a message asks for. It comes without the NUL byte at its end.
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
        // No method gives more than one reply.
        let _: Option<bool> = members.optional("more")?;
        if members.optional("upgrade")? == Some(true) {
            return Err(Refusal::InvalidParameter("upgrade".into()));
        }
        let Some(definition) = definition(interface) else {
            return Err(Refusal::InterfaceNotFound(interface.into()));
        };
        // Before the parameters are looked at, because only the method tells what they can be.
        let take: fn(&mut Members) -> _ = match (interface, name) {
            (SERVICE, "GetInfo") => |_| Ok(Request::GetInfo),
            (SERVICE, "GetInterfaceDescription") => describe_interface,
            _ if has_method(definition, name) => return Err(Refusal::MethodNotImplemented(method)),
            _ => return Err(Refusal::MethodNotFound(method)),
        };
        members.object("parameters", take)
    });
    let reply = match &request {
        Err(Refusal::Close) => return Answer::Close,
        _ if !wants_reply => return Answer::Nothing,
        Err(refusal) => write_error(refusal),
        Ok(request) => write_reply(request),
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
        if let Some((error, parameter, value)) = refusal.error() {
            let error = format!("{SERVICE}.{error}");
            message.member("error").string(&error);
            // This is a string of the request, so it is not longer than one can be there.
            let parameters = message.member("parameters");
            parameters.object(|parameters| parameters.member(parameter).string(value));
        }
    })
}

fn write_reply(request: &Request) -> Result<Vec<u8>, TooLong> {
    write_message(|message| {
        let parameters = message.member("parameters");
        parameters.object(|parameters| match request {
            Request::GetInfo => write_info(parameters),
            Request::GetInterfaceDescription(definition) => {
                parameters.member("description").string(definition);
            }
        });
    })
}

fn write_info(parameters: &mut ObjectWriter<'_>) {
    for (name, value) in [
        ("vendor", "TiVisor"),
        ("product", "TiVisor"),
        ("version", env!("CARGO_PKG_VERSION")),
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
