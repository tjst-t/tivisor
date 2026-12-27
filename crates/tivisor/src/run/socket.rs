//! Where the management API is served, and for whom (3 in
//! `docs/spec/02-management-api/02-vmm-socket.md`).

use std::ffi::OsString;
use std::fs;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;

use tivisor::api::{self, SocketFile};

use super::number;

/// The arguments that are about the management API.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Arguments {
    pub(super) socket: Socket,
    /// Who can connect besides this user and root.
    pub(super) user: Option<libc::uid_t>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Socket {
    /// This process creates it, and removes it at the end.
    Path(PathBuf),
    /// Whoever has started this process has created it, and can use it again for the next one.
    Inherited(RawFd),
}

/// What the kernel shows for a user that the user namespace does not have. That can be anybody.
const UNKNOWN_USER: libc::uid_t = 65534;
/// The administrator can choose another one here.
const UNKNOWN_USER_SETTING: &str = "/proc/sys/kernel/overflowuid";

#[cfg(test)]
impl Arguments {
    pub(super) fn at(path: impl Into<PathBuf>) -> Self {
        Self {
            socket: Socket::Path(path.into()),
            user: None,
        }
    }
}

impl Arguments {
    /// Combines the values of `--api`, `--api-fd` and `--api-user`. The error is a message for the
    /// user.
    pub(super) fn new(
        path: Option<OsString>,
        descriptor: Option<OsString>,
        user: Option<OsString>,
    ) -> Result<Option<Self>, String> {
        let socket = match (path, descriptor) {
            (Some(_), Some(_)) => {
                return Err("--api and --api-fd cannot be used together".into());
            }
            (Some(path), None) => Some(Socket::Path(Self::check_path(path)?)),
            (None, Some(value)) => Some(Socket::Inherited(parse_descriptor(&value)?)),
            (None, None) => None,
        };
        let user = user.map(|value| parse_user(&value)).transpose()?;
        match socket {
            None if user.is_some() => Err("--api-user needs --api or --api-fd".into()),
            None => Ok(None),
            Some(socket) => Ok(Some(Self { socket, user })),
        }
    }

    fn check_path(path: OsString) -> Result<PathBuf, String> {
        // With an empty path, the kernel would choose an address that everybody can use.
        if path.is_empty() {
            return Err("--api needs the path of a file".into());
        }
        if path.len() > api::MAX_PATH {
            return Err(format!(
                "--api {path:?} is too long; the path of a socket can have {} bytes",
                api::MAX_PATH
            ));
        }
        Ok(path.into())
    }

    /// The descriptor that has to stay open when the others are closed.
    pub(super) fn descriptor(&self) -> Option<RawFd> {
        match self.socket {
            Socket::Path(_) => None,
            Socket::Inherited(number) => Some(number),
        }
    }

    /// The path of the file that this process creates.
    pub(super) fn path(&self) -> Option<&PathBuf> {
        match &self.socket {
            Socket::Path(path) => Some(path),
            Socket::Inherited(_) => None,
        }
    }

    /// Whether requests can wait in the socket that were meant for the VM of another process.
    pub(super) fn is_reused(&self) -> bool {
        matches!(self.socket, Socket::Inherited(_))
    }

    /// The socket, and its file if this process has created it. `inherited` are the descriptors that
    /// were not closed. The error is a message for the user.
    pub(super) fn open(
        &self,
        inherited: &[OwnedFd],
    ) -> Result<(UnixListener, Option<SocketFile>), String> {
        // SAFETY: this function has no preconditions.
        self.open_as(inherited, unsafe { libc::geteuid() }, unknown_user())
    }

    /// [`Self::open`] for this user. `unknown` is the number for unknown users on this host.
    fn open_as(
        &self,
        inherited: &[OwnedFd],
        user: libc::uid_t,
        unknown: Option<libc::uid_t>,
    ) -> Result<(UnixListener, Option<SocketFile>), String> {
        match &self.socket {
            Socket::Path(path) => {
                let created = api::create_socket(path).map_err(|e| {
                    let advice = match e.raw_os_error() {
                        Some(libc::EADDRINUSE) => {
                            "\nhint: something is already there; remove it if it is a socket whose \
                             VMM has ended"
                        }
                        _ => "",
                    };
                    format!("cannot create the socket {path:?}: {e}{advice}")
                })?;
                Ok((created.0, Some(created.1)))
            }
            Socket::Inherited(number) => {
                let failed = |reason: String| format!("cannot use --api-fd {number}: {reason}");
                check_own_user(user, unknown).map_err(failed)?;
                let descriptor = inherited.iter().find(|fd| fd.as_raw_fd() == *number);
                let descriptor =
                    descriptor.ok_or_else(|| failed("this descriptor is not open".into()))?;
                let listener = api::inherited_socket(descriptor);
                Ok((listener.map_err(|e| failed(e.to_string()))?, None))
            }
        }
    }
}

fn parse_descriptor(value: &OsString) -> Result<RawFd, String> {
    let descriptor = number(value, "--api-fd")?;
    match RawFd::try_from(descriptor) {
        Ok(descriptor) if descriptor > libc::STDERR_FILENO => Ok(descriptor),
        _ => Err(format!(
            "--api-fd {descriptor}: this must be the number of a descriptor, and not of a standard \
             stream (0 to 2)"
        )),
    }
}

fn parse_user(value: &OsString) -> Result<libc::uid_t, String> {
    check_user(number(value, "--api-user")?, unknown_user())
}

/// Whether only this user, root and the one of `--api-user` can use a socket that this process has not
/// created. The permissions of its file can let everybody connect, and the user IDs then tell who that
/// is. `unknown` is the number for unknown users on this host.
fn check_own_user(user: libc::uid_t, unknown: Option<libc::uid_t>) -> Result<(), String> {
    match unknown {
        None => Err(format!(
            "it is not known who can use it, because {UNKNOWN_USER_SETTING} cannot be read"
        )),
        // They look like root, who can always connect.
        Some(0) => Err(format!(
            "{UNKNOWN_USER_SETTING} is 0, so everybody whom this system does not know could use the \
             API as root"
        )),
        _ if is_unknown(user, unknown) => Err(format!(
            "this process has the user ID {user}, which is also the one of everybody whom this \
             system does not know, so they could all use the API"
        )),
        _ => Ok(()),
    }
}

/// What the administrator has chosen, if that is known.
fn unknown_user() -> Option<libc::uid_t> {
    let setting = fs::read_to_string(UNKNOWN_USER_SETTING);
    setting.ok().and_then(|text| text.trim().parse().ok())
}

/// Whether this user ID can stand for anybody. `unknown` is the number for unknown users on this host.
fn is_unknown(user: libc::uid_t, unknown: Option<libc::uid_t>) -> bool {
    user == UNKNOWN_USER || Some(user) == unknown
}

/// `unknown` is the number for unknown users on this host.
fn check_user(user: u64, unknown: Option<libc::uid_t>) -> Result<libc::uid_t, String> {
    match libc::uid_t::try_from(user) {
        Ok(libc::uid_t::MAX) | Err(_) => Err(format!("--api-user {user} is no user ID")),
        Ok(user) if is_unknown(user, unknown) => Err(format!(
            "--api-user {user}: this is also the user ID of everybody whom this system does not know"
        )),
        Ok(user) => Ok(user),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_socket_of_others_needs_a_user_that_nobody_else_can_be() {
        for (user, unknown, expected) in [
            (1000, Some(65534), None),
            (0, Some(65534), None),
            (1000, Some(1001), None),
            (65534, Some(65534), Some("user ID 65534, which is also")),
            // The kernel can still have used the usual number for them before.
            (65534, Some(1000), Some("user ID 65534, which is also")),
            (1000, Some(1000), Some("user ID 1000, which is also")),
            (0, Some(0), Some("is 0, so everybody")),
            (1000, Some(0), Some("is 0, so everybody")),
            (1000, None, Some("cannot be read")),
            (65534, None, Some("cannot be read")),
        ] {
            let error = check_own_user(user, unknown).err();
            let is_right = match (&error, expected) {
                (None, None) => true,
                (Some(error), Some(part)) => error.contains(part),
                _ => false,
            };
            assert!(is_right, "{user}, {unknown:?}: {error:?}");
        }
        assert_ne!(unknown_user(), None);
    }

    /// This does not open a socket with a path, because that changes the umask of all tests.
    #[test]
    fn a_socket_of_others_is_not_used_if_unknown_users_could_use_it() {
        for (user, unknown, is_possible) in [
            (1000, Some(65534), true),
            (65534, Some(65534), false),
            (1000, Some(1000), false),
            (1000, Some(0), false),
            (1000, None, false),
        ] {
            let name = format!("tivisor-of-others-{}", std::process::id());
            // The path of a socket has to be short, whatever TMPDIR is.
            let path = std::path::Path::new("/tmp").join(name);
            let listener: OwnedFd = UnixListener::bind(&path).unwrap().into();
            fs::remove_file(&path).unwrap();
            let number = listener.as_raw_fd().to_string();
            let arguments = Arguments::new(None, Some(number.into()), None);
            let result = arguments
                .unwrap()
                .unwrap()
                .open_as(&[listener], user, unknown);
            assert_eq!(result.is_ok(), is_possible, "{user}, {unknown:?}");
        }
    }

    #[test]
    fn the_user_that_stands_for_unknown_ones_is_refused() {
        for unknown in [None, Some(65534), Some(1000)] {
            for user in [0, 1000, 1001, 65534] {
                let is_known = user != 65534 && Some(user) != unknown;
                let result = check_user(user.into(), unknown);
                assert_eq!(result.is_ok(), is_known, "{user}, {unknown:?}");
            }
        }
        let setting: libc::uid_t = fs::read_to_string(UNKNOWN_USER_SETTING)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let error = parse_user(&setting.to_string().into()).unwrap_err();
        assert!(error.contains("whom this system does not know"), "{error}");
    }
}
