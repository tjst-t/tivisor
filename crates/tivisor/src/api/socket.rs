//! The file of the socket.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::{fs, io};

/// The longest path of a socket in bytes. The address has room for one more, the NUL byte.
pub const MAX_PATH: usize = 107;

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
    // With permissions that are changed later, others could connect in between.
    // SAFETY: the call has no memory operand.
    let umask = unsafe { libc::umask(0o177) };
    let listener = UnixListener::bind(path);
    // SAFETY: as above.
    unsafe { libc::umask(umask) };
    let listener = listener?;
    // The listener would tell the inode of the socket, which is not the one of the file.
    let file = open(path)?;
    let created = Created {
        path: path.to_owned(),
        id: id(&file.metadata()?),
        _file: file,
    };
    Ok((listener, SocketFile(Arc::new(Mutex::new(Some(created))))))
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
    /// Removes the file, unless there is another one at the path. Only the first call does
    /// anything, because after it, another process can use the path.
    ///
    /// Nobody can connect any more. The connections stay.
    pub fn remove(&self) {
        // The lock is held until the end, so that nobody ends the process before that.
        let mut file = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(created) = file.take()
            && fs::symlink_metadata(&created.path).is_ok_and(|now| id(&now) == created.id)
        {
            // Whoever starts the VM again has to look for a file in any case, because a process
            // that is killed leaves it.
            let _ = fs::remove_file(&created.path);
        }
    }
}
