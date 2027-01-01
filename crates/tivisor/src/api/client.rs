//! The client for the commands of `tivisor`. It does not trust the replies, because a guest could
//! have taken over the VMM: their size and the time for them are limited, and nothing in them can
//! control the terminal.

use std::fmt;
use std::fmt::Write as _;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use super::request::{self, VM};
use super::socket::{address, new_socket};
use super::status::new_instance;
use crate::json::{
    InvalidParameter, Limits, MESSAGE_SIZE, Members, ObjectWriter, read_message, write_request,
};

mod saving;
pub use super::request::SAVE_TIMEOUT;
pub use saving::{
    Current, Job, JobState, PartlyRecorded, cancel, current, is_save_timeout, job, save,
    terminate_saved,
};

/// How long everything together can take. Only the events of a VM come later too.
const TIMEOUT: Duration = Duration::from_secs(10);
/// How long reading what has already come can take after that. This is only a precaution, for a server
/// that continues to send: what is complete takes far less than this.
const LATE_READING: Duration = Duration::from_secs(1);

/// Why a client has no result.
#[derive(Debug)]
pub enum ClientError {
    /// The request was not sent, so it has no effect.
    NotSent(io::Error),
    /// The request was sent, but there is no reply that can be read. Nobody knows whether it had
    /// an effect.
    Unknown(String),
    /// The reply is an error, and the request has changed nothing.
    Refused(String),
    /// The reply is an error, and the request has changed the VM.
    Incomplete(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSent(e) => write!(f, "cannot send the request: {e}"),
            Self::Unknown(reason) => write!(f, "the request was sent, but {reason}"),
            Self::Refused(reason) => write!(f, "the VM refuses the request: {reason}"),
            Self::Incomplete(reason) => {
                write!(f, "the VM has begun with the request, but: {reason}")
            }
        }
    }
}

impl std::error::Error for ClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotSent(e) => Some(e),
            Self::Unknown(_) | Self::Refused(_) | Self::Incomplete(_) => None,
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

/// Asks the VMM with this socket to end its VM and itself. Only the process `instance` does it, or the
/// one that answers now if there is none. This does not wait for the end.
///
/// With the ID of a job in `unchanged_since`, the VM is only ended if it has done nothing since that
/// save. If it has, the error is [`ClientError::is_changed_since_save`]. The ID belongs to one
/// process, so it needs the `instance`.
pub fn terminate(
    socket: &Path,
    instance: Option<&str>,
    unchanged_since: Option<&str>,
) -> Result<(), ClientError> {
    let instance = instance_or_ask(socket, instance.map(str::to_owned))?;
    let write = |message: &mut ObjectWriter<'_>| {
        message.member("parameters").object(|parameters| {
            parameters.member("instance").string(&instance);
            if let Some(job) = unchanged_since {
                parameters.member("unchanged_since").string(job);
            }
        });
    };
    let reply = call(socket, "Terminate", write, TIMEOUT)?;
    read_reply(&reply, read_summary)
}

/// What an operator can want from a VM that continues to exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    /// Stops all vCPUs, and waits until they do.
    Pause,
    /// Lets them run again, and waits until they can, unless a disk has paused the VM too.
    Resume,
    /// Lets the disks try the writes again that have failed. The rest is as for [`Self::Resume`],
    /// unless the operator has paused the VM too.
    RetryDisks,
    /// Does not wait for the guest.
    PressPowerButton,
    /// Does not wait for the next VM.
    Reset,
}

impl Operation {
    fn method(self) -> &'static str {
        match self {
            Self::Pause => "Pause",
            Self::Resume | Self::RetryDisks => "Resume",
            Self::PressPowerButton => "PressPowerButton",
            Self::Reset => "Reset",
        }
    }

    /// How long the VMM can need until its reply.
    fn timeout(self) -> Duration {
        match self {
            Self::Pause | Self::Resume | Self::RetryDisks => request::TIMEOUT,
            Self::PressPowerButton | Self::Reset => Duration::ZERO,
        }
    }
}

/// Names a request, so that it can be sent again without doing it twice. Both only have characters
/// that need no quotes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// No other request has it.
    pub request_id: String,
    /// The process that does the request.
    pub instance: String,
}

impl Identity {
    /// Whether both parts can only have such a value.
    pub fn is_valid(text: &str) -> bool {
        request::is_request_id(text)
    }

    /// Those of a new request, except for what is given. Asks the VMM for its name if necessary. An
    /// error means that nothing was changed.
    pub fn new(
        socket: &Path,
        request_id: Option<String>,
        instance: Option<String>,
    ) -> Result<Self, ClientError> {
        let instance = instance_or_ask(socket, instance)?;
        let request_id = match request_id {
            Some(id) => id,
            None => new_instance().map_err(ClientError::NotSent)?,
        };
        for part in [&request_id, &instance] {
            if !Self::is_valid(part) {
                let reason = format!("{:?} is no name of a request or a process", printable(part));
                return Err(ClientError::NotSent(io::Error::other(reason)));
            }
        }
        Ok(Self {
            request_id,
            instance,
        })
    }
}

/// The name of the process, which the VMM tells if there is no `instance`. An error means that nothing
/// was changed.
///
/// A request with it does nothing if another process gets it, for example because both use the same
/// socket.
pub fn instance_or_ask(socket: &Path, instance: Option<String>) -> Result<String, ClientError> {
    instance_before(socket, instance, Instant::now() + TIMEOUT)
}

fn instance_before(
    socket: &Path,
    instance: Option<String>,
    deadline: Instant,
) -> Result<String, ClientError> {
    if let Some(instance) = instance {
        return Ok(instance);
    }
    let ask = || {
        let reply = send(socket, "GetCapabilities", |_| {}, deadline)?.first(deadline)?;
        let instance: String = read_reply(&reply, |parameters| parameters.required("instance"))?;
        match Identity::is_valid(&instance) {
            true => Ok(instance),
            false => {
                let name = printable(&instance);
                Err(ClientError::Unknown(format!(
                    "{name:?} is no name of a process"
                )))
            }
        }
    };
    ask().map_err(|error| match error {
        ClientError::NotSent(e) => ClientError::NotSent(e),
        error => {
            let reason = format!("the name of the process is unknown: {error}");
            ClientError::NotSent(io::Error::other(reason))
        }
    })
}

/// What the reply tells about the VM after an operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct After {
    /// The number of the VM to wait for, but only after a reset.
    pub boot: Option<u64>,
    /// Its state, for a human.
    pub state: String,
    /// The guest runs, and no pause has begun.
    pub runs: bool,
    /// Somebody has paused it.
    pub is_paused_by_operator: bool,
    /// A disk has paused it.
    pub is_paused_by_disk: bool,
}

/// Asks the VMM with this socket for the operation.
pub fn operate(
    socket: &Path,
    operation: Operation,
    identity: &Identity,
) -> Result<After, ClientError> {
    let write = |message: &mut ObjectWriter<'_>| {
        message.member("parameters").object(|parameters| {
            let Identity {
                request_id,
                instance,
            } = identity;
            parameters.member("request_id").string(request_id);
            parameters.member("instance").string(instance);
            if operation == Operation::RetryDisks {
                let reasons = parameters.member("reasons");
                reasons.array(|reasons| reasons.element().string("disk_error"));
            }
        });
    };
    let timeout = operation.timeout() + TIMEOUT;
    let reply = call(socket, operation.method(), write, timeout)?;
    read_reply(&reply, |parameters| {
        let mut after = parameters.object("summary", |summary| {
            let state: String = summary.required("state")?;
            let activity = summary.optional::<String>("activity")?;
            let reasons = summary.optional::<Vec<String>>("pause_reasons")?;
            let has = |name: &str| reasons.iter().flatten().any(|reason| reason == name);
            Ok::<_, InvalidParameter>(After {
                boot: None,
                runs: state == "running" && activity.as_deref() != Some("pausing"),
                is_paused_by_operator: has("operator"),
                is_paused_by_disk: has("disk_error"),
                state: printable(&state),
            })
        })?;
        if operation == Operation::Reset {
            after.boot = Some(parameters.required("boot")?);
        }
        Ok(after)
    })
}

/// What the VM does now is not needed, but a reply without it is no correct one.
fn read_summary(parameters: &mut Members) -> Result<(), InvalidParameter> {
    parameters.object("summary", |summary| {
        summary.required::<String>("state").map(drop)
    })
}

/// Gives each event from now on to `show`, as lines for a human. This ends without an error after
/// the last event, or when `show` returns false. It also ends when nobody can read from `output`
/// any more. Otherwise it would keep a connection until the next event, which can take days.
pub fn events(
    socket: &Path,
    output: impl AsFd,
    mut show: impl FnMut(&str) -> bool,
) -> Result<(), ClientError> {
    let deadline = Instant::now() + TIMEOUT;
    let write = |message: &mut ObjectWriter<'_>| message.member("more").boolean(true);
    let mut replies = send(socket, "Subscribe", write, deadline)?;
    let mut reply = replies.first(deadline)?;
    loop {
        let (lines, has_ended) = read_reply(&reply, describe_events)?;
        if !lines.is_empty() && !show(&lines) {
            return Ok(());
        }
        if has_ended {
            return Ok(());
        }
        let closed = || io::Error::other("the connection was closed");
        let next = replies.next(Until::NoReader(output.as_fd()));
        reply = match next.and_then(|next| next.ok_or_else(closed)) {
            Ok(next) => next,
            Err(e) if e.kind() == ErrorKind::BrokenPipe => return Ok(()),
            Err(e) => {
                return Err(ClientError::Unknown(format!(
                    "nobody knows how the VM continues or has ended: {e}"
                )));
            }
        };
    }
}

/// A connection that belongs to the serial port of a VM.
#[derive(Debug)]
pub struct ConsoleConnection {
    /// Carries what the guest sends, and what it receives.
    pub stream: UnixStream,
    /// The first part of what the guest has sent.
    pub received: Vec<u8>,
    /// What the VM was doing, for a human.
    pub state: String,
    /// The process of the VM.
    pub instance: String,
}

/// Why there is no console.
#[derive(Debug)]
pub enum ConsoleError {
    /// Another client uses it.
    InUse,
    /// Every other reason. The VM is as before.
    Other(ClientError),
}

/// Connects to the serial port of the VM. `recent_bytes` is how much of its last output comes first.
/// Only the process `instance` accepts this, or the one that answers now if there is none.
pub fn open_console(
    socket: &Path,
    instance: Option<&str>,
    recent_bytes: u32,
    take_over: bool,
) -> Result<ConsoleConnection, ConsoleError> {
    // For both requests, because the user waits for them together.
    let deadline = Instant::now() + TIMEOUT;
    let name = instance_before(socket, instance.map(str::to_owned), deadline);
    let name = name.map_err(ConsoleError::Other)?;
    let write = |message: &mut ObjectWriter<'_>| {
        message.member("upgrade").boolean(true);
        message.member("parameters").object(|parameters| {
            parameters.member("recent_bytes").integer(recent_bytes);
            parameters.member("take_over").boolean(take_over);
            parameters.member("instance").string(&name);
        });
    };
    let open = || {
        let mut replies = send(socket, "OpenConsole", write, deadline)?;
        let reply = replies.first(deadline)?;
        let (state, instance) = read_reply(&reply, |parameters| {
            let state = parameters.object("summary", |summary| summary.required("state"))?;
            Ok((state, parameters.required("instance")?))
        })?;
        Ok((replies, state, instance))
    };
    let (replies, state, instance): (_, String, String) = open().map_err(|error| match error {
        ClientError::Refused(text) if text.starts_with(&format!("{VM}.ConsoleInUse:")) => {
            ConsoleError::InUse
        }
        error => ConsoleError::Other(error),
    })?;
    Ok(ConsoleConnection {
        stream: replies.stream,
        received: replies.received,
        state: printable(&state),
        instance,
    })
}

/// What has become of a VM whose console was closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    /// It has ended, or ends now.
    Ended,
    /// It still exists.
    Continues,
    /// It cannot be asked. The process was killed, or hangs.
    Unknown,
}

/// Finds out what has become of the VM in the process `instance`.
pub fn fate(socket: &Path, instance: &str) -> Fate {
    let deadline = Instant::now() + TIMEOUT;
    let ask = || {
        let left = deadline.saturating_duration_since(Instant::now());
        let current = saving::current_within(socket, left)?;
        // While it is shutting down, it still runs, and the VMM does not close the console.
        Ok::<_, ClientError>(
            current.instance != instance
                || current.state == "ended"
                || current.activity.as_deref() == Some("ending"),
        )
    };
    loop {
        match ask() {
            Ok(true) => return Fate::Ended,
            Ok(false) => return Fate::Continues,
            // The process removes it when it ends.
            Err(ClientError::NotSent(e)) if e.kind() == ErrorKind::NotFound => return Fate::Ended,
            // The file is there, but not the process.
            Err(ClientError::NotSent(e)) if e.kind() == ErrorKind::ConnectionRefused => {
                return Fate::Unknown;
            }
            // The process can have ended before its reply. Then one of the others follows.
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return Fate::Unknown,
        }
    }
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
    send(socket, method, write, deadline)?.first(deadline)
}

/// Sends the request, for which `write` adds what follows the name of the method.
fn send(
    socket: &Path,
    method: &str,
    write: impl FnOnce(&mut ObjectWriter<'_>),
    deadline: Instant,
) -> Result<Replies, ClientError> {
    send_with(socket, method, write, deadline, |stream, request| {
        stream.write_all(request)
    })
}

/// As [`send`], but `transfer` gives the message to the socket.
fn send_with(
    socket: &Path,
    method: &str,
    write: impl FnOnce(&mut ObjectWriter<'_>),
    deadline: Instant,
    transfer: impl FnOnce(&mut UnixStream, &[u8]) -> io::Result<()>,
) -> Result<Replies, ClientError> {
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
    transfer(&mut stream, &request).map_err(not_sent)?;
    Ok(Replies {
        stream,
        received: Vec::new(),
    })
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

/// How long to wait for a reply.
#[derive(Clone, Copy)]
enum Until<'a> {
    Deadline(Instant),
    /// Until nobody can read any more what is written here. The error is then
    /// [`ErrorKind::BrokenPipe`].
    NoReader(BorrowedFd<'a>),
}

/// Receives the replies of one connection. The kernel closes descriptors that come with them, because
/// nobody asks for them.
struct Replies {
    stream: UnixStream,
    /// What follows the last reply. It can contain further ones.
    received: Vec<u8>,
}

impl Replies {
    /// The next one without the NUL byte at its end. `None` if the connection was closed.
    fn next(&mut self, until: Until<'_>) -> io::Result<Option<Vec<u8>>> {
        let mut buffer = [0; 4096];
        // There is no NUL before this position.
        let mut searched = 0;
        // When to give up, once the deadline is over.
        let mut late_end = None;
        loop {
            let new = &self.received[searched..];
            let end = new.iter().position(|&byte| byte == 0);
            let length = searched + end.unwrap_or(new.len());
            if length >= MESSAGE_SIZE {
                return Err(io::Error::other("it is too large"));
            }
            if end.is_some() {
                let rest = self.received.split_off(length + 1);
                let mut reply = std::mem::replace(&mut self.received, rest);
                reply.pop();
                return Ok(Some(reply));
            }
            searched = length;
            let result = match until {
                Until::Deadline(deadline) => match left(deadline) {
                    Ok(left) => {
                        self.stream.set_read_timeout(Some(left))?;
                        self.stream.read(&mut buffer)
                    }
                    // What has come in time still counts, if this process was stopped in between.
                    // So this counts from now, and not from the deadline. A second long stop just
                    // after this can still lose the reply.
                    Err(e) => {
                        let now = Instant::now();
                        if now > *late_end.get_or_insert(now + LATE_READING) {
                            return Err(e);
                        }
                        read_without_waiting(&self.stream, &mut buffer)
                    }
                },
                Until::NoReader(output) => {
                    wait_for_input(self.stream.as_fd(), output)?;
                    self.stream.set_read_timeout(None)?;
                    self.stream.read(&mut buffer)
                }
            };
            match result {
                Ok(0) => return Ok(None),
                Ok(length) => self.received.extend_from_slice(&buffer[..length]),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    return Err(ErrorKind::TimedOut.into());
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// The one that has to come before the `deadline`.
    fn first(&mut self, deadline: Instant) -> Result<Vec<u8>, ClientError> {
        let reply = self.next(Until::Deadline(deadline)).and_then(|reply| {
            reply.ok_or_else(|| {
                io::Error::other(
                    "the connection was closed; this also happens if there are too many \
                     connections, or if the socket belongs to another user",
                )
            })
        });
        reply.map_err(|e| ClientError::Unknown(format!("there is no reply: {e}")))
    }
}

/// Reads what has already come. The kind of the error is `WouldBlock` if that is nothing.
fn read_without_waiting(stream: &UnixStream, buffer: &mut [u8]) -> io::Result<usize> {
    // SAFETY: the pointer is valid for this length.
    let length = unsafe {
        libc::recv(
            stream.as_raw_fd(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            libc::MSG_DONTWAIT,
        )
    };
    usize::try_from(length).map_err(|_| io::Error::last_os_error())
}

/// Waits until there is something to read, or until nobody reads from `output` any more, which is an
/// error.
fn wait_for_input(input: BorrowedFd<'_>, output: BorrowedFd<'_>) -> io::Result<()> {
    // Without an event for the output, only its errors and its end are reported.
    let mut both = [(input, libc::POLLIN), (output, 0)].map(|(fd, events)| libc::pollfd {
        fd: fd.as_raw_fd(),
        events,
        revents: 0,
    });
    loop {
        // SAFETY: the call writes only to the two entries.
        let result = unsafe { libc::poll(both.as_mut_ptr(), 2, -1) };
        if result >= 0 {
            return match both[1].revents {
                0 => Ok(()),
                _ => Err(ErrorKind::BrokenPipe.into()),
            };
        }
        let error = io::Error::last_os_error();
        if error.kind() != ErrorKind::Interrupted {
            return Err(error);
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
            Ok(Err(match error.rsplit('.').next() {
                // The operation can have an effect, or the first one with the same ID can still get
                // one.
                Some("Internal" | "RequestInProgress") => {
                    ClientError::Unknown(format!("nobody knows its effect: {text}"))
                }
                Some("ResumedLate" | "ResumeInterrupted" | "StartFailed") => {
                    ClientError::Incomplete(text)
                }
                _ => ClientError::Refused(text),
            }))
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

/// Describes a reply of `Subscribe` for a human, with one line for each event. Also returns whether
/// the VM has ended.
fn describe_events(parameters: &mut Members) -> Result<(String, bool), InvalidParameter> {
    let mut lines = String::new();
    if parameters.required("missed")? {
        lines.push_str("(older events are lost; tivisor status shows the state)\n");
    }
    let mut has_ended = false;
    let events = parameters.optional_objects("events", |event| {
        let [sequence, time, boot] =
            ["sequence", "time_ms", "boot"].map(|name| event.required::<u64>(name));
        let kind: String = event.required("kind")?;
        has_ended |= kind == "ended";
        let mut line = format!("{} #{} boot {}: {kind}", utc(time?), sequence?, boot?);
        if let Some(code) = event.optional::<String>("code")? {
            let _ = write!(line, " ({code})");
        }
        for name in ["device", "job"] {
            if let Some(name) = event.optional::<String>(name)? {
                let _ = write!(line, " {name}");
            }
        }
        let reasons = event.optional::<Vec<String>>("pause_reasons")?;
        if let Some(reasons) = reasons.filter(|reasons| !reasons.is_empty()) {
            let _ = write!(line, ", paused by {}", reasons.join(", "));
        }
        if let Some(message) = event.optional::<String>("message")? {
            let _ = write!(line, ": {message}");
        }
        Ok::<_, InvalidParameter>(printable(&line))
    })?;
    for line in events.unwrap_or_default() {
        lines.push_str(&line);
        lines.push('\n');
    }
    Ok((lines, has_ended))
}

/// A Unix time in milliseconds as date and time.
fn utc(ms: u64) -> String {
    let (days, ms) = (ms / 86_400_000, ms % 86_400_000);
    // Years that begin in March, so that a leap day is the last one. 400 of them always have the
    // same number of days.
    let days = days + 719_468;
    let (era, day) = (days / 146_097, days % 146_097);
    let year = (day - day / 1_460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let (month, next) = if month < 10 {
        (month + 3, 0)
    } else {
        (month - 9, 1)
    };
    let year = era * 400 + year + next;
    let (hour, minute) = (ms / 3_600_000, ms / 60_000 % 60);
    let (second, ms) = (ms / 1000 % 60, ms % 1000);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{ms:03}Z")
}

/// Describes the type `Status` of the definition for a human.
fn describe_status(status: &mut Members) -> Result<String, InvalidParameter> {
    let mut lines = Vec::new();
    let mut is_reset = false;
    let mut add = |name: &str, value: &str| lines.push(format!("{name:<16}{}", printable(value)));
    let (boot, sequence) = status.object("summary", |summary| {
        add("State:", &summary.required::<String>("state")?);
        if let Some(activity) = summary.optional::<String>("activity")? {
            add("Activity:", &activity);
            is_reset = activity == "resetting";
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
    // While a VM is restored, only its saved data know the size.
    let ram = match ram {
        0 => "not known yet".into(),
        ram => format!("{} MiB", ram >> 20),
    };
    add("RAM:", &ram);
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
    let variables = status.optional_object("uefi_variables", |variables| {
        let state: String = variables.required("state")?;
        let error = variables.optional::<String>("error")?;
        let can_restart = variables.optional::<bool>("can_restart")?;
        Ok::<_, InvalidParameter>(match error {
            // During the reset, nobody has to do it again.
            Some(error) if can_restart == Some(true) && !is_reset => {
                format!("{state}, but a reset can start their process again: {error}")
            }
            Some(error) => format!("{state}, {error}"),
            None => state,
        })
    })?;
    if let Some(variables) = variables {
        add("UEFI variables:", &variables);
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
