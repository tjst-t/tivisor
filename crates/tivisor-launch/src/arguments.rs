//! The arguments of `tivisor-launch`, and those for `tivisor`.

use std::ffi::{OsStr, OsString};
use std::os::fd::RawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

use crate::limits::{Exception, Exceptions, Resource};

const USAGE: &str = "\
Starts tivisor as a user of its own, with the devices and the socket that this user cannot open itself.
This is experimental: the arguments can change in any version.

Usage:
  tivisor-launch --vmm-user USER [--vmm-group GROUP] [--operator-user USER --api PATH]
                 [--tap NAME=TAP]... [--block NAME=PATH]... [--read-only-block NAME=PATH]...
                 [--saved DIR] [--share-network] [--no-limit WHAT]... [--limit-set-outside WHAT]...
                 -- /PATH/OF/tivisor run|restore ...

It starts as root, and becomes tivisor. No process stays root. USER is a name in /etc/passwd or
UID:GID, and GROUP is a name in /etc/group or a number. Use users of their own for each VM.

  --vmm-user USER         The VMM runs as this user, and has no privileges.
  --vmm-group GROUP       One more group for the VMM, usually the one of /dev/kvm.
  --operator-user USER    This user may operate the VM, with tivisor status, save, console and so on.
                          Members of the primary group of this user can connect, but get no answers.
  --api PATH              Creates this socket for the API. Nothing is removed if the name exists. Only
                          root may be able to change the directories of PATH. The socket stays there
                          after the VM has ended.
  --tap NAME=TAP          Opens this tap, which has to belong to the user of the VMM. Write it as
                          --nic-with mac=MAC,mtu=@NAME,fd=@NAME for tivisor.
  --block NAME=PATH       Opens this block device in /dev. Write it as --disk-with fd=@NAME for tivisor.
  --read-only-block NAME=PATH
                          As --block, for --disk-with read-only,fd=@NAME.
  --saved DIR             Opens the files of this saved VM for tivisor restore, which gets them with
                          --saved-with. DIR and the files have to belong to the operator, and only root
                          and the operator may be able to change the directories of DIR.
  --share-network         The VMM stays in the network namespace of the host. Without this, it gets an
                          empty one.

The control group of this process has to limit the memory, the number of tasks and the CPU time.
WHAT is memory, tasks or cpu:
  --no-limit WHAT         Start without this limit.
  --limit-set-outside WHAT
                          Somebody has set this limit where this process cannot see it, for example
                          around a container.

Without root, both of these are necessary, and there is no --vmm-user, --vmm-group,
--operator-user or --saved:
  --same-user             The VMM keeps the user of this process. This separates nothing.
  --share-network

Exit codes, until tivisor runs:
  1  Something has failed. The VM has not started, and none of its data have changed.
  2  The same, because the arguments are wrong.
  3  A defect of tivisor-launch. The VM has not started.
";

/// What to do.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    /// Only print this.
    Show(String),
    /// Become the VMM.
    Start(Arguments),
}

/// Who the VMM is, as the user has written it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UserNames {
    /// The user of this process.
    Same,
    Separate {
        vmm: String,
        vmm_group: Option<String>,
        operator: Option<String>,
    },
}

/// Something that is opened for the VMM.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Device {
    /// How the arguments of `tivisor` name it.
    pub(crate) name: String,
    pub(crate) source: Source,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// The name of the interface.
    Tap(String),
    Block {
        path: PathBuf,
        read_only: bool,
    },
}

/// What `tivisor` has to know of an open device.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Value {
    pub(crate) descriptor: RawFd,
    /// Only for a tap.
    pub(crate) mtu: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Arguments {
    pub(crate) users: UserNames,
    pub(crate) api: Option<PathBuf>,
    /// The directory with a saved VM of the operator.
    pub(crate) saved: Option<PathBuf>,
    pub(crate) share_network: bool,
    pub(crate) devices: Vec<Device>,
    pub(crate) limits: Exceptions,
    /// The absolute path of the program and its arguments, which can have placeholders.
    pub(crate) program: Vec<OsString>,
}

/// Reads the arguments without the name of the program. The error is a message for the user.
pub(crate) fn parse(arguments: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let mut arguments = arguments.peekable();
    match arguments.peek().and_then(|first| first.to_str()) {
        Some("help" | "--help" | "-h") => return Ok(Command::Show(USAGE.into())),
        Some("version" | "--version") => {
            let version = concat!("tivisor-launch ", env!("CARGO_PKG_VERSION"), "\n");
            return Ok(Command::Show(version.into()));
        }
        _ => {}
    }

    let (mut vmm, mut vmm_group, mut operator, mut api) = (None, None, None, None);
    let mut saved = None;
    let (mut same_user, mut share_network) = (false, false);
    let mut devices: Vec<Device> = Vec::new();
    let mut limits = Exceptions::default();
    let program = loop {
        let Some(argument) = arguments.next() else {
            return Err("-- and the program of the VMM are missing".into());
        };
        if argument == "--" {
            break arguments.collect::<Vec<_>>();
        }
        // The names of files can be anything, and all others are text.
        let bytes = argument.as_bytes();
        let (name, joined) = match bytes.iter().position(|b| *b == b'=') {
            Some(end) => (&bytes[..end], Some(OsStr::from_bytes(&bytes[end + 1..]))),
            None => (bytes, None),
        };
        let name = str::from_utf8(name).unwrap_or_default();
        let flag = match name {
            "--same-user" => Some(&mut same_user),
            "--share-network" => Some(&mut share_network),
            _ => None,
        };
        if let Some(flag) = flag {
            if joined.is_some() {
                return Err(format!("{name} has no value"));
            }
            *flag = true;
            continue;
        }
        const WITH_VALUE: [&str; 10] = [
            "--vmm-user",
            "--vmm-group",
            "--operator-user",
            "--api",
            "--saved",
            "--tap",
            "--block",
            "--read-only-block",
            "--no-limit",
            "--limit-set-outside",
        ];
        if !WITH_VALUE.contains(&name) {
            return Err(format!("there is no argument {argument:?}"));
        }
        let value = joined.map(OsStr::to_owned).or_else(|| arguments.next());
        let value = value.ok_or_else(|| format!("{name} needs a value"))?;
        let text = || {
            let text = value.to_str().filter(|text| !text.is_empty());
            text.map(str::to_owned)
                .ok_or_else(|| format!("{name} cannot be {value:?}"))
        };
        let is_new = match name {
            "--vmm-user" => vmm.replace(text()?).is_none(),
            "--vmm-group" => vmm_group.replace(text()?).is_none(),
            "--operator-user" => operator.replace(text()?).is_none(),
            "--api" => api.replace(PathBuf::from(&value)).is_none(),
            "--saved" => saved.replace(PathBuf::from(&value)).is_none(),
            "--no-limit" | "--limit-set-outside" => {
                let resource = Resource::parse(&text()?).ok_or_else(|| {
                    format!("{name} is for memory, tasks or cpu, and not for {value:?}")
                })?;
                let exception = match name {
                    "--no-limit" => Exception::NoLimit,
                    _ => Exception::SetOutside,
                };
                if limits.set(resource, exception) {
                    true
                } else {
                    let name = resource.name();
                    return Err(format!(
                        "write only one of --no-limit {name} and --limit-set-outside {name}"
                    ));
                }
            }
            _ => {
                let device = parse_device(name, &value)?;
                if devices.iter().any(|other| other.name == device.name) {
                    return Err(format!("two devices have the name {:?}", device.name));
                }
                devices.push(device);
                true
            }
        };
        if !is_new {
            return Err(format!("{name} is there twice"));
        }
    };

    let users = match vmm {
        _ if same_user && (vmm.is_some() || vmm_group.is_some() || operator.is_some()) => {
            return Err(
                "--same-user cannot be used with --vmm-user, --vmm-group or --operator-user".into(),
            );
        }
        _ if same_user => UserNames::Same,
        Some(vmm) => UserNames::Separate {
            vmm,
            vmm_group,
            operator,
        },
        None => return Err("--vmm-user is missing".into()),
    };
    match &users {
        UserNames::Separate { operator, .. } if operator.is_some() != api.is_some() => {
            return Err(
                "--api and --operator-user need each other: only the operator can use the API"
                    .into(),
            );
        }
        _ => {}
    }
    let has_operator = matches!(&users, UserNames::Separate { operator, .. } if operator.is_some());
    if saved.is_some() && !has_operator {
        return Err(match users {
            UserNames::Same => {
                "--saved cannot be used with --same-user: the VMM has the same user, so \
                                give the directory to tivisor restore"
            }
            UserNames::Separate { .. } => {
                "--saved needs --operator-user, because the saved VM belongs to the operator"
            }
        }
        .into());
    }
    if saved.is_some() {
        check_restore(&program)?;
    }
    if !program
        .first()
        .is_some_and(|path| path.as_bytes().starts_with(b"/"))
    {
        return Err("after --, the program of the VMM has to have an absolute path".into());
    }
    let arguments = Arguments {
        users,
        api,
        saved,
        share_network,
        devices,
        limits,
        program,
    };
    // Finds all mistakes in the placeholders.
    arguments.fill(&vec![Value::default(); arguments.devices.len()])?;
    Ok(Command::Start(arguments))
}

/// Refuses what cannot restore the files of `--saved`. Later, the error would come from `tivisor`, and
/// leave the socket there.
fn check_restore(program: &[OsString]) -> Result<(), String> {
    if program.get(1).is_none_or(|command| command != "restore") {
        return Err("--saved is only for the command restore of tivisor, after --".into());
    }
    let mut arguments = program[2..].iter().map(|a| a.as_bytes()).peekable();
    while let Some(argument) = arguments.next() {
        if !argument.starts_with(b"-") {
            return Err(format!(
                "restore cannot have {:?}, because --saved is already the directory with the saved VM",
                OsStr::from_bytes(argument)
            ));
        }
        // All others have a value. As for tivisor, it can only begin with -- after an equals sign.
        if argument != b"--paused" && !argument.contains(&b'=') {
            arguments.next_if(|value| !value.starts_with(b"--"));
        }
    }
    Ok(())
}

fn parse_device(argument: &str, value: &OsStr) -> Result<Device, String> {
    let wrong = |problem: &str| format!("{argument} {value:?}: {problem}");
    let bytes = value.as_bytes();
    let end = bytes.iter().position(|b| *b == b'=');
    let end = end.ok_or_else(|| wrong("write a name for it, = and what to open"))?;
    let (name, target) = (&bytes[..end], &bytes[end + 1..]);
    let is_name = |b: &u8| b.is_ascii_alphanumeric() || b"-_".contains(b);
    if name.is_empty() || !name.iter().all(is_name) {
        return Err(wrong("the name can only have letters, digits, - and _"));
    }
    let source = match argument {
        "--tap" => {
            // The kernel gives some of these characters a meaning.
            let is_wrong = |c: char| c.is_whitespace() || c.is_control() || "/:%".contains(c);
            let tap = str::from_utf8(target).ok();
            let tap = tap.filter(|tap| (1..libc::IFNAMSIZ).contains(&tap.len()));
            let tap = tap.filter(|tap| !tap.contains(is_wrong));
            Source::Tap(
                tap.ok_or_else(|| wrong("this cannot be the name of a tap"))?
                    .into(),
            )
        }
        _ => Source::Block {
            path: OsStr::from_bytes(target).into(),
            read_only: argument == "--read-only-block",
        },
    };
    Ok(Device {
        name: String::from_utf8_lossy(name).into_owned(),
        source,
    })
}

impl Arguments {
    /// The program and its arguments with the values of the devices, which are in the order of
    /// [`Self::devices`]. Every device has to be used once. The error is a message for the user, and
    /// does not depend on the values.
    pub(crate) fn fill(&self, values: &[Value]) -> Result<Vec<OsString>, String> {
        let mut unused: Vec<_> = self.devices.iter().zip(values).collect();
        let mut filled = Vec::new();
        let mut program = self.program.iter();
        filled.extend(program.next().cloned());
        while let Some(argument) = program.next() {
            let bytes = argument.as_bytes();
            let end = bytes.iter().position(|b| *b == b'=');
            let (name, joined) = match end {
                Some(end) => (&bytes[..end], Some(&bytes[end + 1..])),
                None => (bytes, None),
            };
            let is_nic = match name {
                b"--api" | b"--api-fd" | b"--api-user" => {
                    return Err(format!(
                        "{argument:?} cannot be used after --, because tivisor-launch opens the \
                         socket: write --api PATH before --"
                    ));
                }
                b"--saved-with" => {
                    let advice = match self.users {
                        UserNames::Same => "give the directory to tivisor restore",
                        UserNames::Separate { .. } => "write --saved DIR before --",
                    };
                    return Err(format!(
                        "{argument:?} cannot be used after --, because tivisor-launch closes what it \
                         has inherited: {advice}"
                    ));
                }
                b"--variables-with" => {
                    return Err(format!(
                        "{argument:?} cannot be used with tivisor-launch yet"
                    ));
                }
                b"--nic" if !self.share_network => {
                    return Err(
                        "--nic opens the tap too late, when the VMM has left the network of \
                                the host: write --tap NAME=TAP before --, and here --nic-with \
                                mac=MAC,mtu=@NAME,fd=@NAME"
                            .into(),
                    );
                }
                b"--nic-with" => true,
                b"--disk-with" => false,
                _ => {
                    filled.push(argument.clone());
                    continue;
                }
            };
            let value = match joined {
                Some(value) => value,
                None => program.next().map_or(&[][..], |value| value.as_bytes()),
            };
            let value = fill_value(is_nic, value, &mut unused).map_err(|e| {
                format!(
                    "{} {:?}: {e}",
                    name.escape_ascii(),
                    OsStr::from_bytes(value)
                )
            })?;
            filled.push(OsString::from_vec(name.to_vec()));
            filled.push(value);
        }
        match unused.first() {
            Some((device, _)) => Err(format!(
                "the device {0:?} is not used: write fd=@{0} in --disk-with or --nic-with after --",
                device.name
            )),
            None => Ok(filled),
        }
    }
}

/// Replaces `fd=@NAME` and `mtu=@NAME`, and removes the device from the list.
fn fill_value(
    is_nic: bool,
    value: &[u8],
    unused: &mut Vec<(&Device, &Value)>,
) -> Result<OsString, String> {
    let options = || value.split(|b| *b == b',');
    // Everything after that belongs to the name of the file.
    if !is_nic && options().any(|option| option.starts_with(b"file=")) {
        return Ok(OsStr::from_bytes(value).to_owned());
    }
    let mut names = options().filter_map(|option| option.strip_prefix(b"fd="));
    let (Some(name), None) = (names.next(), names.next()) else {
        return Err("write one fd=@NAME, with the name of a device".into());
    };
    let name = name.strip_prefix(b"@").ok_or(
        "tivisor-launch passes only what it has opened itself: write fd=@NAME, with the name of a \
         device",
    )?;
    let at = unused.iter().position(|(d, _)| d.name.as_bytes() == name);
    let at = at.ok_or_else(|| {
        let name = OsStr::from_bytes(name);
        format!("there is no device {name:?}, or it is used twice")
    })?;
    let (device, opened) = unused.remove(at);
    let is_read_only = options().any(|option| option == b"read-only");
    match &device.source {
        Source::Tap(_) if !is_nic => return Err("this is a tap, and not a block device".into()),
        Source::Block { .. } if is_nic => {
            return Err("this is a block device, and not a tap".into());
        }
        Source::Block { read_only, .. } if *read_only != is_read_only => {
            return Err(
                "read-only goes with --read-only-block, and only with that, so write both or none"
                    .into(),
            );
        }
        _ => {}
    }
    let filled = options().map(|option| {
        if option.starts_with(b"fd=") {
            return Ok(format!("fd={}", opened.descriptor).into_bytes());
        }
        match option.strip_prefix(b"mtu=@") {
            Some(other) if is_nic && other == name => {
                Ok(format!("mtu={}", opened.mtu).into_bytes())
            }
            Some(_) => Err("mtu=@NAME needs the same name as fd=@NAME"),
            None => Ok(option.to_vec()),
        }
    });
    let filled: Vec<_> = filled.collect::<Result<_, _>>()?;
    Ok(OsString::from_vec(filled.join(&b',')))
}
