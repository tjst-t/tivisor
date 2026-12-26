//! The client for the commands of `tivisor`. It does not trust the replies, because a guest could
//! have taken over the VMM: their size and the time for them are limited, and nothing in them can
//! control the terminal.

use std::fmt;
use std::fmt::Write as _;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use super::request::VM;
use super::socket::{address, new_socket};
use crate::json::{
    InvalidParameter, Limits, MESSAGE_SIZE, Members, ObjectWriter, read_message, write_request,
};

/// How long everything together can take.
const TIMEOUT: Duration = Duration::from_secs(10);

/// Why a client has no result.
#[derive(Debug)]
pub enum ClientError {
    /// The request was not sent, so it has no effect.
    NotSent(io::Error),
    /// The request was sent, but there is no reply that can be read. Nobody knows whether it had
    /// an effect.
    Unknown(String),
    /// The reply is an error.
    Refused(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSent(e) => write!(f, "cannot send the request: {e}"),
            Self::Unknown(reason) => write!(f, "the request was sent, but {reason}"),
            Self::Refused(reason) => write!(f, "the VM refuses the request: {reason}"),
        }
    }
}

impl std::error::Error for ClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotSent(e) => Some(e),
            Self::Unknown(_) | Self::Refused(_) => None,
        }
    }
}

/// How to show a reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Lines for a human. They can change with every version.
    Text,
    /// The whole reply on one line, as the server has sent it. An error is no reply here.
    Json,
}

/// Asks the VMM with this socket for the status of its VM. Returns what to print.
pub fn status(socket: &Path, format: Format) -> Result<String, ClientError> {
    let reply = call(socket, "GetStatus", |_| {}, TIMEOUT)?;
    let status = read_reply(&reply, |parameters| {
        parameters.object("status", describe_status)
    })?;
    Ok(match format {
        Format::Text => status,
        Format::Json => for_terminal(&reply),
    })
}

/// Asks the VMM with this socket to end its VM and itself. If there is an `instance`, only that
/// process does it. This does not wait for the end.
pub fn terminate(socket: &Path, instance: Option<&str>) -> Result<(), ClientError> {
    let write = |message: &mut ObjectWriter<'_>| {
        if let Some(instance) = instance {
            let parameters = message.member("parameters");
            parameters.object(|parameters| parameters.member("instance").string(instance));
        }
    };
    let reply = call(socket, "Terminate", write, TIMEOUT)?;
    // What the VM does now is not needed, but an answer without it is no correct one.
    read_reply(&reply, |parameters| {
        parameters.object("summary", |summary| {
            summary.required::<String>("state").map(drop)
        })
    })
}

/// Calls a method. `write` adds the parameters to the message, if there are any. Returns the reply
/// without the NUL byte at its end.
pub(super) fn call(
    socket: &Path,
    method: &str,
    write: impl FnOnce(&mut ObjectWriter<'_>),
    timeout: Duration,
) -> Result<Vec<u8>, ClientError> {
    let deadline = Instant::now() + timeout;
    let not_sent = |e: io::Error| match e.kind() {
        ErrorKind::WouldBlock => ClientError::NotSent(ErrorKind::TimedOut.into()),
        _ => ClientError::NotSent(e),
    };
    let request = write_request(|message| {
        message.member("method").string(&format!("{VM}.{method}"));
        write(message);
    })
    .map_err(|e| ClientError::NotSent(io::Error::other(e)))?;
    let mut stream = connect(socket, deadline).map_err(not_sent)?;
    stream.write_all(&request).map_err(not_sent)?;
    receive(&mut stream, deadline)
        .map_err(|e| ClientError::Unknown(format!("there is no reply: {e}")))
}

/// The time that is left, for a socket. Zero would mean that there is no limit.
fn left(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    match left.is_zero() {
        true => Err(ErrorKind::TimedOut.into()),
        false => Ok(left),
    }
}

/// Connects, and limits the time for the request. The function of the standard library has no
/// limit, but it can take long if other connections wait already.
fn connect(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    let address = address(path)?;
    let stream = UnixStream::from(new_socket()?);
    loop {
        stream.set_write_timeout(Some(left(deadline)?))?;
        // SAFETY: the address is valid for its size.
        let result = unsafe {
            libc::connect(
                stream.as_raw_fd(),
                (&raw const address).cast(),
                size_of_val(&address) as libc::socklen_t,
            )
        };
        if result == 0 {
            return Ok(stream);
        }
        let error = io::Error::last_os_error();
        if error.kind() != ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Receives one message. The kernel closes descriptors that come with it, because nobody asks for
/// them.
fn receive(stream: &mut UnixStream, deadline: Instant) -> io::Result<Vec<u8>> {
    let mut message = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        stream.set_read_timeout(Some(left(deadline)?))?;
        let new = match stream.read(&mut buffer) {
            Ok(0) => {
                return Err(io::Error::other(
                    "the connection was closed; this also happens if there are too many \
                     connections, or if the socket belongs to another user",
                ));
            }
            Ok(length) => &buffer[..length],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Err(ErrorKind::TimedOut.into()),
            Err(e) => return Err(e),
        };
        // Nothing follows, because there was only one request.
        let end = new.iter().position(|&byte| byte == 0);
        message.extend_from_slice(&new[..end.unwrap_or(new.len())]);
        if message.len() >= MESSAGE_SIZE {
            return Err(io::Error::other("it is too large"));
        }
        if end.is_some() {
            return Ok(message);
        }
    }
}

/// Reads the parameters of a reply with `take`, or the error.
fn read_reply<T>(
    message: &[u8],
    take: impl FnOnce(&mut Members) -> Result<T, InvalidParameter>,
) -> Result<T, ClientError> {
    let unknown = |reason: String| {
        ClientError::Unknown(format!("this program cannot read the reply: {reason}"))
    };
    let object = read_message(message, Limits::RESPONSE).map_err(|e| unknown(e.to_string()))?;
    let result = object.read_known(|members| {
        let Some(error) = members.optional::<String>("error")? else {
            return members.object("parameters", take).map(Ok);
        };
        // The errors of `org.varlink.service` have no text, but the name of what is wrong.
        members.object("parameters", |parameters| {
            let mut text = printable(&error);
            for name in ["message", "method", "parameter", "interface"] {
                if let Ok(Some(more)) = parameters.optional::<String>(name) {
                    text = format!("{text}: {}", printable(&more));
                }
            }
            Ok(Err(ClientError::Refused(text)))
        })
    });
    result.unwrap_or_else(|InvalidParameter(name)| {
        Err(unknown(format!("wrong value of {:?}", printable(&name))))
    })
}

/// Whether a terminal could show something else because of this character: a control character, or
/// an invisible one that changes the order or the lines of the text around it.
fn is_misleading(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{61c}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{feff}'
        )
}

/// Replaces what could control the terminal or mislead the reader.
fn printable(text: &str) -> String {
    let replace = |c: char| match is_misleading(c) {
        true => char::REPLACEMENT_CHARACTER,
        false => c,
    };
    text.chars().map(replace).collect()
}

/// The same JSON on one line, without what could control the terminal or mislead the reader. It
/// was read already, so such characters are only between the values, or are those that JSON allows
/// in a string.
fn for_terminal(message: &[u8]) -> String {
    let mut text = String::new();
    for c in String::from_utf8_lossy(message).chars() {
        match c {
            '\n' | '\r' | '\t' => text.push(' '),
            c if is_misleading(c) => {
                let _ = write!(text, "\\u{:04x}", u32::from(c));
            }
            c => text.push(c),
        }
    }
    text.push('\n');
    text
}

/// Describes the type `Status` of the definition for a human.
fn describe_status(status: &mut Members) -> Result<String, InvalidParameter> {
    let mut lines = Vec::new();
    let mut add = |name: &str, value: &str| lines.push(format!("{name:<16}{}", printable(value)));
    let (boot, sequence) = status.object("summary", |summary| {
        add("State:", &summary.required::<String>("state")?);
        if let Some(activity) = summary.optional::<String>("activity")? {
            add("Activity:", &activity);
        }
        let reasons = summary.optional::<Vec<String>>("pause_reasons")?;
        if let Some(reasons) = reasons.filter(|reasons| !reasons.is_empty()) {
            add("Paused by:", &reasons.join(", "));
        }
        let [boot, sequence] = ["boot", "sequence"].map(|name| summary.required::<u64>(name));
        Ok::<_, InvalidParameter>((boot?, sequence?))
    })?;
    if let Some(error) = status.optional::<String>("error")? {
        add("Error:", &error);
    }
    let resets = status.object("resets", |resets| {
        let count = resets.required::<u64>("count")?;
        let mut text = count.to_string();
        if let Some(reason) = resets.optional::<String>("last_reason")? {
            text = format!("{text}, the last one: {reason}");
        }
        let fault = resets.optional::<String>("last_triple_fault")?;
        Ok::<_, InvalidParameter>((text, fault))
    })?;
    add("Resets:", &resets.0);
    if let Some(fault) = resets.1 {
        add("Triple fault:", &fault);
    }
    let ram: u64 = status.required("ram_bytes")?;
    add("RAM:", &format!("{} MiB", ram >> 20));
    let vcpus = status.optional_objects("vcpus", |vcpu| {
        let [id, thread] = ["id", "thread"].map(|name| vcpu.required::<u64>(name));
        Ok::<_, InvalidParameter>(format!("{}={}", id?, thread?))
    })?;
    let vcpus = vcpus.unwrap_or_default();
    add("vCPUs:", &vcpus.len().to_string());
    if !vcpus.is_empty() {
        add("vCPU threads:", &vcpus.join(" "));
    }
    let devices = status.optional_objects("devices", |device| {
        let slot: u64 = device.required("slot")?;
        let [id, state] = ["id", "state"].map(|name| device.required::<String>(name));
        let mut text = format!("{} (slot {slot}): {}", id?, state?);
        if let Some(error) = device.optional::<String>("error")? {
            text = format!("{text}, {error}");
        }
        Ok::<_, InvalidParameter>(text)
    })?;
    for device in devices.unwrap_or_default() {
        add("Device:", &device);
    }
    let blockers = status.optional_objects("blockers", |blocker| {
        let code: String = blocker.required("code")?;
        let operations: Vec<String> = blocker.required("operations")?;
        let device = blocker.optional::<String>("device")?;
        let device = device.map_or(String::new(), |device| format!(" ({device})"));
        Ok::<_, InvalidParameter>(format!("{} by {code}{device}", operations.join(", ")))
    })?;
    for blocker in blockers.unwrap_or_default() {
        add("Prevented:", &blocker);
    }
    status.object("isolation", |isolation| {
        let enabled = isolation.required::<bool>("enabled")?;
        let [calls, files] = ["seccomp", "landlock"].map(|name| isolation.required::<String>(name));
        let mut text = format!(
            "{}, seccomp: {}, Landlock: {}",
            if enabled { "on" } else { "off" },
            calls?,
            files?
        );
        if let Some(error) = isolation.optional::<String>("error")? {
            text = format!("{text} ({error})");
        }
        add("Isolation:", &text);
        Ok::<_, InvalidParameter>(())
    })?;
    add("Instance:", &status.required::<String>("instance")?);
    add("Boot:", &boot.to_string());
    add("Last event:", &sequence.to_string());
    lines.push(String::new());
    Ok(lines.join("\n"))
}
