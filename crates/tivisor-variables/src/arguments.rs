//! The arguments of `tivisor-variables`.

use std::ffi::{OsStr, OsString};
use std::os::fd::RawFd;
use std::path::PathBuf;

pub(crate) const USAGE: &str = "\
Keeps the UEFI variables of one VM, for tivisor run --variables-with. This is experimental: no keys
for Secure Boot can be set yet.

Usage:
  tivisor-variables create STORE --template none
  tivisor-variables serve STORE --fd N [--for-restore [--new-store]]
  tivisor-variables serve STORE --socket PATH --peer-user UID [--for-restore [--new-store]]
  tivisor-variables serve STORE --listen-fd N --peer-user UID
  tivisor-variables keep STORE --fd N --control-fd M [--for-restore [--new-store]]

STORE is a directory that only the user of this process can access. It is never created here. Use a
user of its own for each VM, and another one for the VMM. Otherwise a VMM that the guest has taken
over can change the variables.

create       Fills an empty directory with the first UEFI variables, and shows their name for the
             ownership record of the VM. If the standard output is closed or is /dev/null, it
             creates nothing.
  --template none     There are no keys, so Secure Boot is not active. There is no other template
                      yet.

serve        Answers one VMM, and ends with it. Signals to stop count only until the VMM has
             connected: later, the guest may still need its variables to turn off.
  --fd N              This descriptor is a socket that is connected to the VMM.
  --socket PATH       Create this socket and wait for the VMM. It is removed after the VMM has
                      connected. If the name exists, nothing is removed or replaced: after a crash,
                      remove an old socket yourself. Everybody may connect to the socket itself
                      (mode 0666), because the VMM is another user who does not own it. So put it
                      into a directory that only root, this user and the VMM can access.
                      Connections of other users than UID are closed.
  --listen-fd N       As --socket, but with a socket of systemd that waits for connections already.
  --peer-user UID     The number of the user of the VMM.
  --for-restore       The VMM restores a saved VM, and may replace all variables with the saved
                      ones. The VMM has to connect within 30 seconds. Never use this for other
                      starts.
  --new-store         STORE is empty, and gets the saved variables.

keep         Runs serve in a child process, and starts it again when the VMM asks for that after a
             failure. It is made for tivisor-launch, and nothing uses it yet. It ignores the usual
             signals to stop, and ends when the VMM ends or has finished.
  --fd N              As for serve.
  --control-fd M      This descriptor is a second socket that is connected to the VMM, for its
                      requests to start serve again. While the VMM runs, it must not close it.
  --for-restore, --new-store
                      As for serve, but only for the first one.

Exit codes of serve:
  0  The VMM has finished.
  1  It ended before the VM could run. Prepared variables may have changed or been removed, but not
     the valid ones, nor the keys that the VM last used.
  2  The arguments are wrong.
  3  The VM may have run, and the VMM has not finished. The last change of the variables may be
     stored or not.

Those of keep are the same. After 0 and 1, no process that it has started is left. After 3 or a
signal, there may be one. It writes a message if it knows that, but a missing message does not prove
that there is none.
";

/// Where the VMM is.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Connection {
    Connected(RawFd),
    Socket { path: PathBuf, user: u32 },
    Listening { socket: RawFd, user: u32 },
}

/// What the VMM can do before the VM runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Start {
    Usual,
    Restore { is_new: bool },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Help,
    Version,
    Create {
        store: PathBuf,
    },
    Serve {
        store: PathBuf,
        connection: Connection,
        start: Start,
    },
    Keep {
        store: PathBuf,
        connection: RawFd,
        control: RawFd,
        start: Start,
    },
}

/// Reads the arguments without the name of the program. Every option can be there once.
pub(crate) fn parse(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let mut arguments = arguments.into_iter();
    let command = arguments.next().ok_or("a command is missing")?;
    let rest: Vec<_> = arguments.collect();
    let is_command = ["create", "serve", "keep"]
        .iter()
        .any(|name| command == *name);
    // Later, it can be the value of an option.
    if is_command
        && rest
            .first()
            .is_some_and(|word| word == "--help" || word == "-h")
    {
        return Ok(Command::Help);
    }
    let rest = Options::new(rest.into_iter());
    match command.to_str() {
        Some("help" | "--help" | "-h") => Ok(Command::Help),
        Some("version" | "--version") => Ok(Command::Version),
        Some("create") => create(rest?),
        Some("serve") => serve(rest?),
        Some("keep") => keep(rest?),
        _ => Err(format!("there is no command {command:?}")),
    }
}

/// What follows the command.
#[derive(Default)]
struct Options {
    store: Option<PathBuf>,
    values: Vec<(&'static str, Option<OsString>)>,
}

impl Options {
    fn new(mut arguments: impl Iterator<Item = OsString>) -> Result<Self, String> {
        const WITH_VALUE: [&str; 6] = [
            "--template",
            "--fd",
            "--control-fd",
            "--socket",
            "--listen-fd",
            "--peer-user",
        ];
        const FLAGS: [&str; 2] = ["--for-restore", "--new-store"];
        let mut options = Self::default();
        while let Some(argument) = arguments.next() {
            let find = |names: &[&'static str]| names.iter().copied().find(|n| argument == *n);
            let (name, value) = if let Some(name) = find(&FLAGS) {
                (name, None)
            } else if let Some(name) = find(&WITH_VALUE) {
                let value = arguments.next().ok_or(format!("{name} needs a value"))?;
                (name, Some(value))
            } else if argument.as_encoded_bytes().starts_with(b"-") {
                return Err(format!("there is no argument {argument:?}"));
            } else if options.store.is_none() && !argument.is_empty() {
                options.store = Some(argument.into());
                continue;
            } else {
                return Err(format!("{argument:?} is one argument too many"));
            };
            if options.values.iter().any(|(other, _)| *other == name) {
                return Err(format!("{name} is there twice"));
            }
            options.values.push((name, value));
        }
        Ok(options)
    }

    fn take(&mut self, name: &str) -> Option<Option<OsString>> {
        let at = self.values.iter().position(|(other, _)| *other == name)?;
        Some(self.values.remove(at).1)
    }

    fn value(&mut self, name: &str) -> Option<OsString> {
        self.take(name).flatten()
    }

    /// Everything has to be used.
    fn finish(self, command: &str) -> Result<PathBuf, String> {
        if let Some((name, _)) = self.values.first() {
            return Err(format!("{name} cannot be used here with {command}"));
        }
        let missing = "the directory with the UEFI variables is missing";
        self.store.ok_or(missing.into())
    }
}

fn create(mut options: Options) -> Result<Command, String> {
    let template = options.value("--template").ok_or("--template is missing")?;
    if template != "none" {
        return Err(format!("there is no template {template:?}"));
    }
    let store = options.finish("create")?;
    Ok(Command::Create { store })
}

fn serve(mut options: Options) -> Result<Command, String> {
    let found = ["--fd", "--socket", "--listen-fd"].map(|name| (name, options.value(name)));
    let mut found = found
        .into_iter()
        .filter_map(|(name, value)| Some((name, value?)));
    let (Some((name, value)), None) = (found.next(), found.next()) else {
        return Err("exactly one of --fd, --socket and --listen-fd is necessary".into());
    };
    let connection = match name {
        "--fd" => Connection::Connected(descriptor(name, &value)?),
        _ => {
            let user = options.value("--peer-user");
            let user = user.ok_or(format!("{name} needs --peer-user"))?;
            let user = number::<u32>(&user).filter(|user| *user != u32::MAX);
            let user = user.ok_or("--peer-user has to be the number of a user")?;
            match name {
                "--socket" => Connection::Socket {
                    path: value.into(),
                    user,
                },
                _ => Connection::Listening {
                    socket: descriptor(name, &value)?,
                    user,
                },
            }
        }
    };
    let start = start(&mut options)?;
    // systemd would start another process for the next connection, with which a VMM that somebody has
    // taken over could replace the keys (8.5).
    if name == "--listen-fd" && start != Start::Usual {
        return Err("--for-restore cannot be used with --listen-fd".into());
    }
    let store = options.finish("serve")?;
    Ok(Command::Serve {
        store,
        connection,
        start,
    })
}

fn start(options: &mut Options) -> Result<Start, String> {
    let is_new = options.take("--new-store").is_some();
    match options.take("--for-restore") {
        Some(_) => Ok(Start::Restore { is_new }),
        None if is_new => Err("--new-store needs --for-restore".into()),
        None => Ok(Start::Usual),
    }
}

fn keep(mut options: Options) -> Result<Command, String> {
    let mut number = |name: &str| {
        let value = options.value(name);
        descriptor(name, &value.ok_or(format!("{name} is missing"))?)
    };
    let (connection, control) = (number("--fd")?, number("--control-fd")?);
    if connection == control {
        return Err("--fd and --control-fd need different descriptors".into());
    }
    let start = start(&mut options)?;
    let store = options.finish("keep")?;
    Ok(Command::Keep {
        store,
        connection,
        control,
        start,
    })
}

/// Only digits.
fn number<T: std::str::FromStr>(text: &OsStr) -> Option<T> {
    let text = text.to_str()?;
    let is_number = !text.is_empty() && text.bytes().all(|c| c.is_ascii_digit());
    text.parse().ok().filter(|_| is_number)
}

fn descriptor(name: &str, text: &OsStr) -> Result<RawFd, String> {
    let number = number::<RawFd>(text).filter(|number| *number > libc::STDERR_FILENO);
    number.ok_or_else(|| format!("{name} needs the number of an open descriptor, from 3"))
}
