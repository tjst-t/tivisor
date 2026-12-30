//! The socket of the API, which the operator can use and the VMM cannot replace (8.2).

use std::ffi::CString;
use std::fmt::Display;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use tivisor_common::open_file::identity;

use crate::paths::Directory;
use crate::privileges::UMASK;
use crate::users::{self, User};
use crate::{check, warn};

/// As `tivisor` does it for its own socket.
const WAITING_CONNECTIONS: libc::c_int = 16;

/// Dropping this removes the name, if it is still that of this socket. The start of the VMM drops
/// nothing.
pub(crate) struct Socket {
    pub(crate) listener: OwnedFd,
    path: PathBuf,
    directory: Directory,
    name: CString,
    /// The device and the inode, as soon as they are known.
    identity: Option<(u64, u64)>,
}

/// What the user has to do about a socket that is left. A lock or a connection that fails is not enough
/// to know that the VM has ended (9.1).
fn how_to_remove(path: &Path) -> String {
    format!(
        "Remove it (rm {path:?}) only when no process of this VM is left. With systemd, that is when \
         the control group of the service is gone, or its file cgroup.events says \"populated 0\". A \
         connection that fails, a free lock, or a service that has failed does not show that"
    )
}

fn address(path: &Path) -> Result<libc::sockaddr_un, String> {
    // SAFETY: all fields can be zero.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let path = path.as_os_str().as_bytes();
    // The zero at the end has to fit too.
    if path.len() >= address.sun_path.len() {
        let max = address.sun_path.len() - 1;
        return Err(format!("the path of a socket can only have {max} bytes"));
    }
    for (to, from) in address.sun_path.iter_mut().zip(path) {
        *to = *from as libc::c_char;
    }
    Ok(address)
}

impl Socket {
    /// Creates the socket for root and the group of the operator. Without an operator, only the user of
    /// this process can connect. The error is a message for the user.
    pub(crate) fn create(path: &Path, operator: Option<User>) -> Result<Self, String> {
        let failed = |e: &dyn Display| format!("cannot create the socket {path:?}: {e}");
        // Clients need the real path.
        address(path).map_err(|e| failed(&e))?;
        let (directory, name) = Directory::of(path).map_err(|e| failed(&e))?;
        let address_path = directory.path_of(&name);
        let address = address(&address_path).map_err(|e| failed(&e))?;
        let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
        // SAFETY: the call has no memory operand.
        let listener = check(unsafe { libc::socket(libc::AF_UNIX, kind, 0) });
        // SAFETY: it was just created and has no other owner.
        let listener = listener.map(|file| unsafe { OwnedFd::from_raw_fd(file as libc::c_int) });
        let listener = listener.map_err(|e| failed(&e))?;

        // SAFETY: the calls have no operands.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let gid = operator.map_or(gid, |operator| operator.gid);
        let mode = if operator.is_some() { 0o660 } else { 0o600 };
        let bind = || {
            // The socket has its permissions from the beginning. This is the only thread.
            // SAFETY: the call has no memory operand.
            unsafe { libc::umask(!mode & 0o777) };
            let len = size_of_val(&address) as libc::socklen_t;
            // SAFETY: the address is valid for the call and has this length.
            let result = check(unsafe {
                libc::bind(listener.as_raw_fd(), (&raw const address).cast(), len)
            });
            // SAFETY: as above.
            unsafe { libc::umask(UMASK) };
            result.map_err(|e| match e.kind() {
                io::ErrorKind::AddrInUse => {
                    let advice = how_to_remove(path);
                    format!("the socket {path:?} exists already. {advice}")
                }
                _ => failed(&e),
            })?;
            // From here on, every return removes the name, also if the group cannot be changed back.
            Ok(Self {
                listener,
                path: path.into(),
                directory,
                name,
                identity: None,
            })
        };
        // Without CAP_CHOWN, the group cannot be set later. The kernel takes it from the process.
        let mut socket = match operator {
            Some(_) => users::with_effective(User { uid, gid }, bind)?,
            None => bind()?,
        };
        let status = socket.directory.status(&socket.name);
        let status = status.map_err(|e| failed(&e))?;
        socket.identity = Some(identity(&status));
        // A directory can give its own group to new files.
        let expected = (uid, gid, libc::S_IFSOCK | mode);
        let found = (status.st_uid, status.st_gid, status.st_mode);
        if found != expected {
            return Err(failed(
                &"it got the wrong owner, group or permissions. The directory must not have the \
                  setgid bit or default access control lists",
            ));
        }
        // The permissions do not show an access control list, which could let the VMM connect. Only root
        // can change the directory, so this is still the same file.
        let path = CString::new(address_path.as_os_str().as_bytes());
        let path = path.map_err(|e| failed(&e))?;
        let name = c"system.posix_acl_access";
        // SAFETY: both strings end with a zero, and the kernel writes nothing without a buffer.
        let list =
            check(
                unsafe { libc::lgetxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) }
                    as i64,
            );
        match list.map_err(|e| (e.raw_os_error(), e)) {
            Err((Some(libc::ENODATA | libc::EOPNOTSUPP), _)) => {}
            Err((_, e)) => {
                return Err(failed(&format!(
                    "cannot look for an access control list: {e}"
                )));
            }
            Ok(_) => {
                return Err(failed(
                    &"it got an access control list, so others could connect. The directory must not have \
                      default access control lists",
                ));
            }
        }
        // SAFETY: the call has no memory operand.
        check(unsafe { libc::listen(socket.listener.as_raw_fd(), WAITING_CONNECTIONS) })
            .map_err(|e| failed(&e))?;
        Ok(socket)
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let removed = match self.directory.status(&self.name) {
            // Only root can have removed it, or replaced it by something else.
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Ok(status) if self.identity.is_some_and(|own| own != identity(&status)) => Ok(()),
            Ok(_) => self.directory.remove(&self.name),
            Err(e) => Err(e),
        };
        // The user of the VMM cannot do it.
        if let Err(e) = removed {
            let path = &self.path;
            warn(format_args!(
                "the socket {path:?} is still there ({e}), and the next start fails because of it. {}",
                how_to_remove(path)
            ));
        }
    }
}
