//! The file of the socket.

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::mem::{self, MaybeUninit};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::{fs, io};

use crate::seccomp::Allowed;

/// The longest path of a socket in bytes. The address has room for one more, the NUL byte.
pub const MAX_PATH: usize = 107;

/// How many connections can wait until they are accepted. The next client then waits in `connect`,
/// or gets an error if it does not want to wait. Each one that is accepted counts for the rate, so
/// with the usual number of 4096, a short burst would delay all other clients for a long time.
pub(super) const BACKLOG: libc::c_int = 16;

/// The device and the inode, which identify a file while it exists or is open.
type Id = (u64, u64);

fn id(metadata: &fs::Metadata) -> Id {
    (metadata.dev(), metadata.ino())
}

/// Opens what is at the path only to identify it. While this is open, no other file gets the same
/// inode, even if somebody removes this one. Does not follow a symbolic link, because `bind` does
/// not do that either.
fn open(path: &Path) -> io::Result<File> {
    let flags = libc::O_PATH | libc::O_NOFOLLOW;
    OpenOptions::new().read(true).custom_flags(flags).open(path)
}

/// Creates a socket that accepts connections, and that only this user and root can connect to.
/// Fails if there is anything at the path.
///
/// This must be called before the process starts any thread, because it changes the umask for a
/// moment.
pub fn create_socket(path: &Path) -> io::Result<(UnixListener, SocketFile)> {
    // The file has the right permissions from the beginning. Changing them later could change
    // another file that somebody has put there.
    // SAFETY: the call has no memory operand.
    let umask = unsafe { libc::umask(0o177) };
    let bound = bind(path);
    // SAFETY: as above.
    unsafe { libc::umask(umask) };
    let (socket, file) = bound?;
    // Only now, so that whoever can connect finds a file that is known already.
    // SAFETY: the call has no memory operand.
    if unsafe { libc::listen(socket.as_raw_fd(), BACKLOG) } != 0 {
        let error = io::Error::last_os_error();
        file.remove();
        return Err(error);
    }
    Ok((socket.into(), file))
}

/// Another descriptor of a socket that somebody else has created, for [`Server::start`]. Fails if it
/// is not one that accepts connections of this host.
///
/// The connections get some options from it. Those that give the receiver more than it asks for would
/// use the room for the descriptors of a request, so a socket with them is refused. To turn them off
/// here would be too late for the connections that wait already.
///
/// [`Server::start`]: super::Server::start
pub fn inherited_socket(descriptor: &OwnedFd) -> io::Result<UnixListener> {
    let invalid = |text| io::Error::new(io::ErrorKind::InvalidInput, text);
    let option = |name| match option(descriptor, name) {
        Err(e) if e.raw_os_error() == Some(libc::ENOTSOCK) => Err(invalid("it is no socket")),
        result => result,
    };
    if (option(libc::SO_DOMAIN)?, option(libc::SO_TYPE)?) != (libc::AF_UNIX, libc::SOCK_STREAM) {
        return Err(invalid("it is no UNIX stream socket"));
    }
    if option(libc::SO_ACCEPTCONN)? == 0 {
        return Err(invalid("the socket does not listen for connections"));
    }
    for (name, text) in PASS_OPTIONS {
        match option(name) {
            Ok(0) => {}
            // An option that this kernel does not have is not on.
            Err(e) if e.raw_os_error() == Some(libc::ENOPROTOOPT) => {}
            Ok(_) => return Err(invalid(text)),
            Err(e) => return Err(e),
        }
    }
    match option(SO_PASSRIGHTS) {
        // A client could not send the descriptors for a save.
        Ok(0) => {
            return Err(invalid(
                "the option SO_PASSRIGHTS of the socket is off (AcceptFileDescriptors= of systemd), \
                 but it must be on",
            ));
        }
        // On a kernel without this option, every socket accepts descriptors.
        Err(e) if e.raw_os_error() == Some(libc::ENOPROTOOPT) => {}
        result => _ = result?,
    }
    Ok(descriptor.try_clone()?.into())
}

/// They give the receiver more than it asks for.
const PASS_OPTIONS: [(libc::c_int, &str); 3] = [
    (
        libc::SO_PASSCRED,
        "the socket has the option SO_PASSCRED (PassCredentials= of systemd), which must be off",
    ),
    (
        libc::SO_PASSSEC,
        "the socket has the option SO_PASSSEC (PassSecurity= of systemd), which must be off",
    ),
    (
        SO_PASSPIDFD,
        "the socket has the option SO_PASSPIDFD (PassPIDFD= of systemd), which must be off",
    ),
];

/// From `asm-generic/socket.h`.
pub(super) const SO_PASSPIDFD: libc::c_int = 76;

/// From `asm-generic/socket.h`, since Linux 6.16. Unlike the others, it is on by default.
const SO_PASSRIGHTS: libc::c_int = 83;

/// Reads a number that the kernel has about the socket.
fn option(socket: &OwnedFd, name: libc::c_int) -> io::Result<libc::c_int> {
    let mut value: libc::c_int = 0;
    let mut size = size_of_val(&value) as libc::socklen_t;
    // SAFETY: the buffer is valid for the given size.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            name,
            (&raw mut value).cast(),
            &mut size,
        )
    };
    match result {
        0 => Ok(value),
        _ => Err(io::Error::last_os_error()),
    }
}

/// The address of a socket with this path.
pub(super) fn address(path: &Path) -> io::Result<libc::sockaddr_un> {
    // SAFETY: all fields can be zero.
    let mut address: libc::sockaddr_un = unsafe { mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    // The kernel would use an abstract name, which has no permissions, or another path. The last
    // byte stays zero.
    if bytes.is_empty() || bytes.len() > MAX_PATH || bytes.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    for (to, from) in address.sun_path.iter_mut().zip(bytes) {
        *to = *from as libc::c_char;
    }
    Ok(address)
}

/// A socket without an address.
pub(super) fn new_socket() -> io::Result<OwnedFd> {
    // SAFETY: the call has no memory operand.
    let socket = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if socket < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `socket` was just created and has no other owner.
    Ok(unsafe { OwnedFd::from_raw_fd(socket) })
}

/// Creates a socket with a file at the path. Nobody can connect to it yet.
pub(super) fn bind(path: &Path) -> io::Result<(OwnedFd, SocketFile)> {
    let address = address(path)?;
    let socket = new_socket()?;
    // Keeps a number for the file below. If the process has no more, this fails before the file
    // exists.
    let reserved = socket.try_clone()?;
    let size = mem::size_of_val(&address) as libc::socklen_t;
    // SAFETY: the address is valid for its size.
    if unsafe { libc::bind(socket.as_raw_fd(), (&raw const address).cast(), size) } != 0 {
        return Err(io::Error::last_os_error());
    }
    drop(reserved);
    // The socket itself would tell another inode, not the one of the file. Only a process that
    // could remove the files here anyway can put another one there before this looks.
    let identified = open(path).and_then(|file| Ok((id(&file.metadata()?), file)));
    let (id, file) = identified.map_err(|e| {
        // Without the identity, this does not remove it. It could be another file by now.
        let text = format!("cannot look at {path:?} after creating it, so it stays there: {e}");
        io::Error::new(e.kind(), text)
    })?;
    let created = Created {
        path: path.to_owned(),
        id,
        _file: file,
    };
    Ok((socket, SocketFile(Arc::new(Mutex::new(Some(created))))))
}

/// The identity of what is at the path. Does not follow a symbolic link.
///
/// The functions of the standard library and of the C library use other system calls in some
/// versions, and a thread with a list cannot make these.
fn id_at(path: &Path) -> io::Result<Id> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut status = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the path ends with a zero byte, and the kernel writes a `stat` to the other
    // argument, which has the same layout in the C library on x86-64.
    let result = unsafe { libc::syscall(libc::SYS_lstat, path.as_ptr(), status.as_mut_ptr()) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call has succeeded.
    let status = unsafe { status.assume_init() };
    Ok((status.st_dev, status.st_ino))
}

#[derive(Debug)]
struct Created {
    path: PathBuf,
    id: Id,
    /// Keeps the inode in use.
    _file: File,
}

/// The file of a socket that [`create_socket`] has created.
#[derive(Debug, Clone)]
pub struct SocketFile(Arc<Mutex<Option<Created>>>);

impl SocketFile {
    /// The directory of the file, only to identify it.
    pub(crate) fn directory(&self) -> io::Result<File> {
        let file = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let path = file.as_ref().and_then(|created| created.path.parent());
        let path = match path {
            None => return Err(io::ErrorKind::NotFound.into()),
            // The path is only a name.
            Some(path) if path.as_os_str().is_empty() => Path::new("."),
            Some(path) => path,
        };
        let flags = libc::O_PATH | libc::O_DIRECTORY;
        OpenOptions::new().read(true).custom_flags(flags).open(path)
    }

    /// Allows a thread to call [`Self::remove`]. This does not limit which files it removes, but
    /// [`crate::isolation`] does.
    #[doc(hidden)]
    pub fn allow_remove(allowed: &mut Allowed) {
        allowed.add(libc::SYS_lstat, []);
        allowed.add(libc::SYS_unlink, []);
    }

    /// Removes the file, unless there is another one at the path. Only the first call does
    /// anything, because after it, another process can use the path.
    ///
    /// Nobody can connect any more. The connections stay.
    pub fn remove(&self) {
        // The lock is held until the end, so that nobody ends the process before that.
        let mut file = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(created) = file.take()
            && id_at(&created.path).is_ok_and(|now| now == created.id)
        {
            // Whoever starts the VM again has to look for a file in any case, because a process
            // that is killed leaves it.
            let _ = fs::remove_file(&created.path);
        }
    }
}
