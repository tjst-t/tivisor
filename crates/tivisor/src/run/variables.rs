//! `--variables-with`: the connection to `tivisor-variables`, which keeps the UEFI variables of the VM
//! (3.5, 7.1 and 7.2 in `docs/spec/03-firmware-boot/06-variable-service.md`).
//!
//! The order matters, together with that of the ownership record ([`super::ownership`]):
//!
//! 1. [`Arguments::connect`], before the process is restricted.
//! 2. [`Service::start`] and [`Service::open`], after that. The record then decides about the start. If
//!    the VM is restored, [`Service::load`] follows, before its RAM is read.
//! 3. [`Service::prepare`], when the VM exists, and if it was restored, when it has to continue. The record then gets the generation.
//! 4. The machine lets the other process use it, just before anything of the VM runs.
//! 5. [`Service::finish`], when nothing of the VM is left. The record then gets the last generation.
//!
//! If the process fails and `renew-fd=` is given, a reset repeats all of it with another process, without
//! [`Service::load`] and with the record of the VM that has just ended ([`super::end::reopen_variables`]).
//!
//! **The other process is not trusted.** What it says is never the reason to tell the user that
//! something is as before.

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use tivisor::api::MAX_PATH;
use tivisor::ownership::VariableStore;
use tivisor::uefi_variables::Variables;
use tivisor_common::generation::{Generation, Reason};
use tivisor_common::variables::restart::RestartClient;
use tivisor_common::variables::{
    Client, Hello, Image, Note, Opened, Recorded, Reply, Request, Saved, Timeouts,
};

use super::Boot;
use super::image_info::InfoSource;
use super::ownership::{FoundVariables, Ready};

use crate::output::Output;
use tivisor::received;

pub(super) const NAME: &str = "--variables-with";

/// How long the other process can take until it accepts the connection. It can have been started
/// together with this one.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_INTERVAL: Duration = Duration::from_millis(20);

/// What this version cannot do yet, for every start.
pub(super) const IS_EXPERIMENTAL: &str = "warning: --variables-with is experimental: there is no way yet to \
    set the keys for Secure Boot";

/// If nobody can reset a VM that has failed.
pub(super) const RENEWAL_IS_UNUSED: &str = "warning: renew-fd= of --variables-with is not used, because \
    only a reset uses it, and without --failure-timeout, the VM ends as soon as its UEFI variables fail";

/// Why the process does not start with `--isolation off`.
pub(super) const NEEDS_ISOLATION: &str = "--variables-with cannot be used with --isolation off: a guest \
    that takes this process over could then change the ownership record, which protects the UEFI variables";

/// The arguments that the VM needs in addition. The error is a message for the user.
pub(super) fn check_other_arguments(boot: &Boot, has_record: bool) -> Result<(), String> {
    match boot {
        Boot::Firmware {
            info: InfoSource::Nowhere,
            ..
        } => Err(format!(
            "{NAME} needs --firmware-info if the image is a descriptor, because TiVisor has to know \
             what kind of image it is"
        )),
        Boot::Firmware { .. } | Boot::SavedFirmware if has_record => Ok(()),
        Boot::Firmware { .. } | Boot::SavedFirmware => Err(format!(
            "{NAME} needs --ownership, because nothing else notices that the UEFI variables are old \
             ones"
        )),
        Boot::Kernel { .. } => Err(format!(
            "{NAME} cannot be used with --kernel, because only a VM that starts from firmware has \
             UEFI variables"
        )),
    }
}

/// The value of `--variables-with`.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Arguments {
    /// An inherited socket that is connected.
    Descriptor {
        number: RawFd,
        /// Another one, at which `tivisor-variables keep` starts the process again after a failure.
        renew: Option<RawFd>,
    },
    /// Where the other process waits for one connection.
    Socket(PathBuf),
}

/// As in the command line, for messages.
impl fmt::Display for Arguments {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Descriptor {
                number,
                renew: None,
            } => write!(f, "{NAME} fd={number}"),
            Self::Descriptor {
                number,
                renew: Some(renew),
            } => write!(f, "{NAME} renew-fd={renew},fd={number}"),
            Self::Socket(path) => write!(f, "{NAME} socket={path:?}"),
        }
    }
}

impl Arguments {
    /// The error is a message for the user.
    pub(super) fn parse(value: &OsStr) -> Result<Self, String> {
        let bytes = value.as_bytes();
        let number = |text, name| {
            received::parse_number(text).ok_or(format!(
                "{NAME} needs the number of a descriptor after {name}, from 3 on, not {value:?}"
            ))
        };
        if let Some(text) = bytes.strip_prefix(b"fd=") {
            return Ok(Self::Descriptor {
                number: number(text, "fd=")?,
                renew: None,
            });
        }
        if let Some(text) = bytes.strip_prefix(b"renew-fd=") {
            let comma = text.iter().position(|byte| *byte == b',');
            let (renew, rest) = text.split_at(comma.unwrap_or(text.len()));
            let renew = number(renew, "renew-fd=")?;
            let Some(text) = rest.strip_prefix(b",fd=") else {
                return Err(format!(
                    "{NAME} needs fd=N after renew-fd={renew}, not {value:?}"
                ));
            };
            return Ok(Self::Descriptor {
                number: number(text, "fd=")?,
                renew: Some(renew),
            });
        }
        let Some(path) = bytes.strip_prefix(b"socket=") else {
            return Err(format!(
                "{NAME} is fd=N, renew-fd=M,fd=N or socket=PATH, not {value:?}"
            ));
        };
        if path.is_empty() || path.len() > MAX_PATH {
            return Err(format!(
                "{NAME} needs a path with 1 to {MAX_PATH} bytes after socket="
            ));
        }
        Ok(Self::Socket(
            std::ffi::OsString::from_vec(path.to_vec()).into(),
        ))
    }

    /// The inherited descriptors, which have to stay open.
    pub(super) fn descriptors(&self) -> impl Iterator<Item = RawFd> {
        let (number, renew) = match self {
            Self::Descriptor { number, renew } => (Some(*number), *renew),
            Self::Socket(_) => (None, None),
        };
        number.into_iter().chain(renew)
    }

    /// The one of `tivisor-variables keep`.
    pub(super) fn renewal(&self) -> Option<RawFd> {
        match self {
            Self::Descriptor { renew, .. } => *renew,
            Self::Socket(_) => None,
        }
    }

    /// Uses the connection to `tivisor-variables keep`. Whoever calls this has to keep the second
    /// descriptor until the process ends, also if nobody uses the first one: `keep` takes it for the end
    /// of the process if the connection is closed, and then kills the process with the variables. The
    /// error is a message for the user.
    pub(super) fn connect_renewal(
        &self,
        inherited: &[OwnedFd],
    ) -> Result<Option<(RestartClient, OwnedFd)>, String> {
        let Some(number) = self.renewal() else {
            return Ok(None);
        };
        let failed = |e: io::Error| format!("cannot use renew-fd= of {self}: {e}");
        let socket = received::duplicate(inherited, number).map_err(failed)?;
        let kept = socket.try_clone().map_err(failed)?;
        let client = RestartClient::new(socket).map_err(failed)?;
        Ok(Some((client, kept)))
    }

    /// Connects to the other process, but sends nothing. `is_over` means that nobody wants the VM any
    /// more. The error is a message for the user.
    pub(super) fn connect(
        &self,
        inherited: &[OwnedFd],
        is_over: impl Fn() -> bool,
        messages: &Output,
    ) -> Result<Client, String> {
        let socket = match self {
            Self::Descriptor { number, .. } => received::duplicate(inherited, *number),
            Self::Socket(path) => connect_patiently(path.as_os_str(), is_over),
        };
        let failed = |e: io::Error| format!("cannot use {self}: {e}");
        let socket = socket.map_err(failed)?;
        // SAFETY: the call has no memory operand and cannot fail.
        let own_user = unsafe { libc::geteuid() };
        if matches!(self, Self::Socket(_)) && peer_user(&socket).map_err(failed)? == own_user {
            messages.message(
                "warning: the process with the UEFI variables has the same user as TiVisor, so a guest \
                 that takes this process over could be able to change them without the checks; use \
                 another user for tivisor-variables",
            );
        }
        Client::new(socket, Timeouts::USUAL).map_err(failed)
    }
}

/// Tries again as long as the other process may still start.
fn connect_patiently(path: &OsStr, is_over: impl Fn() -> bool) -> io::Result<OwnedFd> {
    let deadline = Instant::now() + super::limit(CONNECT_TIMEOUT);
    loop {
        let error = match connect(path) {
            Ok(socket) => return Ok(socket),
            Err(e) => e,
        };
        let can_change = matches!(
            error.raw_os_error(),
            Some(libc::ENOENT | libc::ECONNREFUSED | libc::EAGAIN)
        );
        if !can_change || Instant::now() >= deadline || is_over() {
            return Err(error);
        }
        thread::sleep(CONNECT_INTERVAL);
    }
}

/// Does not wait: if too many others wait for the same process, the error is `EAGAIN`.
fn connect(path: &OsStr) -> io::Result<OwnedFd> {
    let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    // SAFETY: the call has no memory operand.
    let socket = unsafe { libc::socket(libc::AF_UNIX, kind, 0) };
    if socket < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: it is new and has no other owner.
    let socket = unsafe { OwnedFd::from_raw_fd(socket) };
    // SAFETY: all fields can be zero.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    // The path is not longer than `MAX_PATH`, so there is a zero after it.
    for (to, from) in address.sun_path.iter_mut().zip(path.as_bytes()) {
        *to = *from as libc::c_char;
    }
    let len = size_of_val(&address) as libc::socklen_t;
    // SAFETY: the address is valid for the call and has this length.
    let result = unsafe { libc::connect(socket.as_raw_fd(), (&raw const address).cast(), len) };
    match result {
        0 => Ok(socket),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Who has created the socket that accepts the connection.
fn peer_user(socket: &OwnedFd) -> io::Result<libc::uid_t> {
    let mut peer = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = size_of_val(&peer) as libc::socklen_t;
    // SAFETY: the value and its length are valid for the call.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut peer).cast(),
            &raw mut len,
        )
    };
    match result {
        0 => Ok(peer.uid),
        _ => Err(io::Error::last_os_error()),
    }
}

/// The other process, for the steps of a start and an end.
#[derive(Clone)]
pub(super) struct Service {
    variables: Variables,
    messages: Output,
    /// How the user has named the other process.
    source: String,
    /// When nobody waits for an answer any longer, besides the time for each of them.
    deadline: Option<Instant>,
}

impl Service {
    /// Creates the thread for the connection that `arguments` have made. With `restarts`, a reset can get
    /// another one.
    pub(super) fn start(
        client: Client,
        restarts: Option<RestartClient>,
        arguments: &Arguments,
        messages: Output,
    ) -> Result<Self, String> {
        let variables = Variables::start_with(client, restarts)
            .map_err(|e| format!("cannot start the thread for the UEFI variables: {e}"))?;
        Ok(Self {
            variables,
            messages,
            source: arguments.to_string(),
            deadline: None,
        })
    }

    /// The same, with the time that all steps have together.
    pub(super) fn until(&self, deadline: Instant) -> Self {
        Self {
            deadline: Some(deadline),
            ..self.clone()
        }
    }

    /// The argument for the other process.
    pub(super) fn source(&self) -> &str {
        &self.source
    }

    /// For the machine.
    pub(super) fn variables(&self) -> Variables {
        self.variables.clone()
    }

    /// Nobody waits for the reply longer than `is_over` is false. The error is a message for the user.
    fn ask(&self, request: Request, is_over: impl Fn() -> bool) -> Result<Reply, String> {
        self.ask_with_hint(request, "", is_over)
    }

    /// `hint` is for the user if there is no answer.
    fn ask_with_hint(
        &self,
        request: Request,
        hint: &str,
        is_over: impl Fn() -> bool,
    ) -> Result<Reply, String> {
        match self.variables.call(request, self.deadline, is_over) {
            Ok(Reply::Refused(refusal)) => {
                let note = match refusal.note.is_empty() {
                    true => String::new(),
                    false => format!("; {}", refusal.note),
                };
                Err(format!(
                    "the process with the UEFI variables has refused to start the VM{note}"
                ))
            }
            Ok(reply) => Ok(reply),
            Err(e) => Err(format!("cannot use the UEFI variables: {e}{hint}")),
        }
    }

    fn tell(&self, note: &Note) {
        if !note.is_empty() {
            self.messages.message(&format!("warning: {note}"));
        }
    }

    /// Checks that both programs fit to each other.
    pub(super) fn greet(&self, is_over: impl Fn() -> bool) -> Result<(), String> {
        let hello = Hello::new(Image::Variables);
        self.ask(Request::Hello(hello), is_over).map(drop)
    }

    /// What the store has for this record. This changes nothing. `saved` is the generation in the saved
    /// data of a VM that is restored.
    pub(super) fn open(
        &self,
        recorded: Recorded,
        saved: Option<Generation>,
        is_over: impl Fn() -> bool,
    ) -> Result<FoundVariables, String> {
        let Reply::Opened(opened) = self.ask(Request::Open(recorded), is_over)? else {
            return Err(WRONG_REPLY.into());
        };
        self.tell(&opened.note);
        let Opened {
            is_new,
            store: _,
            candidate,
            newest,
            unused,
            note: _,
        } = *opened;
        let mut store = match is_new {
            true => VariableStore::empty(),
            false => VariableStore::new(unused).ok_or(WRONG_REPLY)?,
        };
        if let Some(newest) = newest {
            store = store.with_newest(newest);
        }
        if let Some(saved) = saved {
            store = store.with_saved(saved);
        }
        Ok(FoundVariables {
            is_from_restore: candidate
                .as_ref()
                .is_some_and(|c| c.is_prepared && c.reason == Reason::Restored),
            candidate: candidate.map(|candidate| candidate.generation),
            store,
            source: self.source.clone(),
        })
    }

    /// Gives the other process the variables of the saved data, after the record has decided that the VM
    /// may continue with them. This changes nothing.
    pub(super) fn load(&self, saved: Saved, is_over: impl Fn() -> bool) -> Result<(), String> {
        // Such a process does not say why it ends: for it, this is a VMM that somebody has taken over.
        const HINT: &str =
            ". This also happens if tivisor-variables serve was started without --for-restore";
        match self.ask_with_hint(Request::Load(saved), HINT, is_over)? {
            // Whether they are those of the store decides `Prepare`, and before it the record.
            Reply::Loaded { is_candidate: _ } => Ok(()),
            _ => Err(WRONG_REPLY.into()),
        }
    }

    /// Lets the other process prepare what the record has decided about, and tells the record. Nothing
    /// that the next start could use has changed after an error, or after this alone.
    pub(super) fn prepare_for(
        &self,
        ready: &mut Ready,
        is_over: impl Fn() -> bool,
    ) -> Result<Generation, String> {
        let creates = ready.creates_variables().ok_or(
            "TiVisor has a defect: the record does not know that the VM keeps its variables",
        )?;
        let generation = self.prepare(creates, is_over)?;
        ready.set_variables(generation.clone())?;
        Ok(generation)
    }

    /// Returns the generation for this start. With `creates`, it is a new one.
    pub(super) fn prepare(
        &self,
        creates: bool,
        is_over: impl Fn() -> bool,
    ) -> Result<Generation, String> {
        match self.ask(Request::Prepare { creates }, is_over)? {
            Reply::Prepared { generation, note } => {
                self.tell(&note);
                Ok(generation)
            }
            _ => Err(WRONG_REPLY.into()),
        }
    }

    /// Ends the connection, and returns the generation for the next start. `started` is the one of this
    /// start, which the record has.
    pub(super) fn finish(
        &self,
        started: &Generation,
        deadline: Instant,
    ) -> Result<Generation, String> {
        let reply = self
            .variables
            .call(Request::Finish, Some(deadline), || false);
        let last = match reply {
            Ok(Reply::Finished(last)) => last,
            Ok(_) => return Err(WRONG_REPLY.into()),
            Err(e) => return Err(e.to_string()),
        };
        check_last(started, last)
    }
}

/// For a VM without a record, which is refused. The message says that nobody has looked at the store.
pub(super) fn nothing_found(service: &Service) -> FoundVariables {
    FoundVariables {
        candidate: None,
        is_from_restore: false,
        store: VariableStore::default(),
        source: service.source.clone(),
    }
}

/// The connection already checks this.
const WRONG_REPLY: &str = "the process with the UEFI variables has sent a wrong reply";

/// The next start would take whatever the record names for the newest variables. So the record only gets
/// what can come after `started`. The connection has checked this too, but nothing depends on that.
fn check_last(started: &Generation, last: Option<Generation>) -> Result<Generation, String> {
    let last =
        last.ok_or("the process with the UEFI variables says that there are none any more")?;
    if last.store != started.store {
        return Err("the process with the UEFI variables has told another store at the end".into());
    }
    let is_possible = match last.number == started.number {
        true => last == *started,
        false => {
            last.number.owner == started.number.owner
                && last.number.sequence > started.number.sequence
        }
    };
    match is_possible {
        true => Ok(last),
        false => Err(
            "the process with the UEFI variables has told older ones than those of the start"
                .into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use tivisor_common::generation::{GenerationNumber, StoreId};

    use super::*;

    #[test]
    fn the_value_is_a_descriptor_or_a_path() {
        let parse = |text: &str| Arguments::parse(OsStr::new(text));
        let descriptor = |number, renew| Ok(Arguments::Descriptor { number, renew });
        assert_eq!(parse("fd=7"), descriptor(7, None));
        assert_eq!(parse("renew-fd=8,fd=7"), descriptor(7, Some(8)));
        assert_eq!(parse("socket=a,b"), Ok(Arguments::Socket("a,b".into())));
        let longest = "x".repeat(MAX_PATH);
        assert!(parse(&format!("socket={longest}")).is_ok());
        let too_long = format!("socket={longest}x");
        for wrong in [
            "",
            "7",
            "fd=",
            "fd=2",
            "fd=+7",
            "fd=7,",
            "socket=",
            "path=a",
            "FD=7",
            "renew-fd=8",
            "renew-fd=8,",
            "renew-fd=,fd=7",
            "renew-fd=2,fd=7",
            "renew-fd=8,fd=2",
            "renew-fd=8,fd=7,",
            "renew-fd=8,socket=a",
            "fd=7,renew-fd=8",
            &too_long,
        ] {
            assert!(parse(wrong).is_err(), "{wrong}");
        }
        for (value, descriptors) in [
            ("fd=7", &[7][..]),
            ("renew-fd=8,fd=7", &[7, 8]),
            ("socket=a", &[]),
        ] {
            let arguments = parse(value).unwrap();
            let found: Vec<_> = arguments.descriptors().collect();
            assert_eq!(found, descriptors);
            assert_eq!(arguments.renewal(), descriptors.get(1).copied());
        }
    }

    /// The path comes from the command line, but whoever has made that can have got it from somebody else.
    #[test]
    fn a_message_has_no_control_characters_of_the_path() {
        let value = Arguments::parse(OsStr::new("socket=a\u{1b}[2J\nb")).unwrap();
        assert_eq!(
            value.to_string(),
            r#"--variables-with socket="a\u{1b}[2J\nb""#
        );
    }

    /// Whoever ends the start does not wait for a process that never comes.
    #[test]
    fn nobody_waits_for_the_socket_after_the_end() {
        let asked = std::cell::Cell::new(0);
        let is_over = || {
            asked.set(asked.get() + 1);
            asked.get() == 2
        };
        let path = std::env::temp_dir().join("tivisor-nobody-creates-this-socket");
        let error = connect_patiently(path.as_os_str(), is_over).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(asked.get(), 2);
    }

    #[test]
    fn the_last_generation_comes_from_the_first_one() {
        let generation = |store, owner, sequence, hash| Generation {
            store: StoreId::from_bytes([store; 16]),
            number: GenerationNumber { owner, sequence },
            hash: vec![hash],
        };
        let started = generation(1, 5, 7, 1);
        for (last, is_right) in [
            (Some(generation(1, 5, 7, 1)), true),
            (Some(generation(1, 5, 8, 2)), true),
            (Some(generation(1, 5, 7, 2)), false),
            (Some(generation(1, 5, 6, 1)), false),
            (Some(generation(1, 4, 9, 1)), false),
            (Some(generation(1, 6, 1, 1)), false),
            (Some(generation(2, 5, 8, 1)), false),
            (None, false),
        ] {
            let result = check_last(&started, last.clone());
            assert_eq!(result.ok(), last.filter(|_| is_right));
        }
    }
}
