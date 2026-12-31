//! Finds files for root, one directory after the other, so that nobody else can choose what root uses.
//!
//! Every directory on the way must belong to root, and nobody else may be able to write to it. Only for
//! files of the operator and for the UEFI variables, the directories can belong to their user too. What was
//! checked is what is used: each step begins at a descriptor of the checked directory, and no path is
//! read again.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};

use tivisor_common::open_file::status;

use crate::check;

/// Links that lead to links. The ones of udev need one step.
const MOST_LINKS: usize = 8;

/// A directory that only root can change, or also one other user.
pub(crate) struct Directory {
    file: OwnedFd,
    path: PathBuf,
}

/// One of its entries, which can be anything. It is only a name of the file, and not open.
struct Entry {
    file: OwnedFd,
    status: libc::stat,
}

impl Entry {
    fn kind(&self) -> libc::mode_t {
        self.status.st_mode & libc::S_IFMT
    }

    /// Whether root is the owner, or the user who has started this process without root. This is the real
    /// user, because the effective one can be that of the VMM for a moment.
    fn is_own(&self) -> bool {
        // SAFETY: the call has no operands.
        let user = unsafe { libc::getuid() };
        [0, user].contains(&self.status.st_uid)
    }

    fn belongs_to(&self, user: Option<u32>) -> bool {
        user == Some(self.status.st_uid)
    }
}

/// Opens only the name, without following a link.
fn open_entry(directory: libc::c_int, name: &CStr) -> io::Result<Entry> {
    let flags = libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: the name ends with a zero.
    let file = check(unsafe { libc::openat(directory, name.as_ptr(), flags) })?;
    // SAFETY: it was just created and has no other owner.
    let file = unsafe { OwnedFd::from_raw_fd(file as libc::c_int) };
    let status = status(&file)?;
    Ok(Entry { file, status })
}

fn string(name: &OsStr) -> Result<CString, String> {
    CString::new(name.as_bytes()).map_err(|_| "a name has a zero byte".into())
}

/// Where a walk is.
struct Walk {
    directory: Directory,
    /// Everybody can create files here, but not replace those of others (the sticky bit).
    is_shared: bool,
    /// Whose directories are allowed besides those of root.
    other: Option<u32>,
}

impl Walk {
    fn new(other: Option<u32>) -> Result<Self, String> {
        let entry = open_entry(libc::AT_FDCWD, c"/").map_err(|e| format!("cannot open /: {e}"))?;
        Self::at(entry, "/".into(), other)
    }

    fn at(entry: Entry, path: PathBuf, other: Option<u32>) -> Result<Self, String> {
        let mode = entry.status.st_mode;
        match entry.kind() {
            libc::S_IFDIR => {}
            libc::S_IFLNK => {
                return Err(format!(
                    "{path:?} is a link to a directory. Write the path without links"
                ));
            }
            _ => return Err(format!("{path:?} is not a directory")),
        }
        if !entry.is_own() && !entry.belongs_to(other) {
            return Err(format!(
                "the directory {path:?} belongs to the user {}, who could replace what is in it",
                entry.status.st_uid
            ));
        }
        let is_writable = mode & 0o022 != 0;
        let is_shared = mode & libc::S_ISVTX != 0;
        if is_writable && !is_shared {
            return Err(format!(
                "other users can write to the directory {path:?}, and could replace what is in it"
            ));
        }
        Ok(Self {
            directory: Directory {
                file: entry.file,
                path,
            },
            is_shared: is_writable,
            other,
        })
    }

    fn entry(&self, name: &OsStr) -> Result<(Entry, PathBuf), String> {
        let path = match name == ".." {
            true => {
                let path = self.directory.path.parent();
                path.unwrap_or(&self.directory.path).to_owned()
            }
            false => self.directory.path.join(name),
        };
        let entry = open_entry(self.directory.file.as_raw_fd(), &string(name)?);
        let entry = entry.map_err(|e| format!("cannot use {path:?}: {e}"))?;
        Ok((entry, path))
    }

    fn enter(&mut self, name: &OsStr) -> Result<(), String> {
        let (entry, path) = self.entry(name)?;
        *self = Self::at(entry, path, self.other)?;
        Ok(())
    }

    /// The directory at the end of a walk.
    fn end(self) -> Result<Directory, String> {
        match self.is_shared {
            true => Err(format!(
                "other users can create files in the directory {:?}",
                self.directory.path
            )),
            false => Ok(self.directory),
        }
    }
}

/// The parts of a path that begins at the root and has no parts with a meaning.
pub(crate) fn parts(path: &Path) -> Result<Vec<&OsStr>, String> {
    let mut components = path.components();
    let is_absolute = components.next() == Some(Component::RootDir);
    let parts: Option<Vec<_>> = components
        .map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect();
    // This also finds two slashes, one at the end, and a single point, which `components` hides.
    let len = |parts: &[&OsStr]| parts.iter().map(|part| part.len() + 1).sum::<usize>();
    match parts {
        Some(parts)
            if is_absolute && !parts.is_empty() && len(&parts) == path.as_os_str().len() =>
        {
            Ok(parts)
        }
        _ => Err(
            "write an absolute path without \"..\", \".\" or \"//\", and without \"/\" at the end"
                .into(),
        ),
    }
}

impl Directory {
    /// The directory of the last part of the path, and that part, which does not have to exist.
    pub(crate) fn of(path: &Path) -> Result<(Self, CString), String> {
        let parts = parts(path)?;
        let (name, parents) = parts.split_last().ok_or("the path has no name")?;
        let mut walk = Walk::new(None)?;
        for parent in parents {
            walk.enter(parent)?;
        }
        Ok((walk.end()?, string(name)?))
    }

    /// The directory with this path, which has to belong to this user, whose name is for messages. Those
    /// on the way can belong to the user or to root.
    pub(crate) fn of_user(path: &Path, user: u32, name: &str) -> Result<Self, String> {
        let mut walk = Walk::new(Some(user))?;
        for part in parts(path)? {
            walk.enter(part)?;
        }
        let directory = walk.end()?;
        let status = status(&directory.file).map_err(|e| e.to_string())?;
        if status.st_uid != user {
            return Err(format!(
                "the directory belongs to the user {}, and not to {name} ({user})",
                status.st_uid
            ));
        }
        Ok(directory)
    }

    /// Whether nobody but the owner has any permission. `of_user` lets others read. The error continues a
    /// sentence.
    pub(crate) fn check_private(&self) -> Result<(), String> {
        let status = status(&self.file).map_err(|e| e.to_string())?;
        match status.st_mode & 0o7777 {
            mode if mode & 0o077 != 0 => Err(format!(
                "only its owner may have access to it, but it has the permissions {mode:03o}"
            )),
            _ => Ok(()),
        }
    }

    /// Opens a file for reading, whatever it is. This does not follow a link, and does not wait for
    /// another process.
    pub(crate) fn open(&self, name: &CStr) -> io::Result<OwnedFd> {
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY;
        // SAFETY: the name ends with a zero.
        let file = check(unsafe {
            libc::openat(
                self.file.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC,
            )
        })?;
        // SAFETY: it was just created and has no other owner.
        Ok(unsafe { OwnedFd::from_raw_fd(file as libc::c_int) })
    }

    /// A path for calls that cannot use a descriptor. It leads to this directory, whatever its name is.
    pub(crate) fn path_of(&self, name: &CStr) -> PathBuf {
        let directory = Path::new("/proc/self/fd").join(self.file.as_raw_fd().to_string());
        directory.join(OsStr::from_bytes(name.to_bytes()))
    }

    /// What has this name, without following a link.
    pub(crate) fn status(&self, name: &CStr) -> io::Result<libc::stat> {
        open_entry(self.file.as_raw_fd(), name).map(|entry| entry.status)
    }

    pub(crate) fn remove(&self, name: &CStr) -> io::Result<()> {
        // SAFETY: the name ends with a zero.
        check(unsafe { libc::unlinkat(self.file.as_raw_fd(), name.as_ptr(), 0) }).map(|_| ())
    }
}

/// A file that was found, and is not open yet.
pub(crate) struct Node {
    file: OwnedFd,
    pub(crate) status: libc::stat,
    /// The path that was asked for, and where each link leads. The last one has no link.
    pub(crate) names: Vec<PathBuf>,
}

impl Node {
    /// Follows links in the last part of the path. The directories to which they lead have the same
    /// conditions.
    pub(crate) fn find(path: &Path) -> Result<Self, String> {
        let mut names: Vec<OsString> = parts(path)?.into_iter().map(OsStr::to_owned).collect();
        names.reverse();
        let mut walk = Walk::new(None)?;
        let mut found = Vec::new();
        while let Some(name) = names.pop() {
            if !names.is_empty() || name == ".." {
                walk.enter(&name)?;
                continue;
            }
            let (entry, path) = walk.entry(&name)?;
            found.push(path.clone());
            if entry.kind() != libc::S_IFLNK {
                walk.end()?;
                return Ok(Self {
                    file: entry.file,
                    status: entry.status,
                    names: found,
                });
            }
            if walk.is_shared || !entry.is_own() || found.len() > MOST_LINKS {
                return Err(format!(
                    "the link {path:?} is not only from root, or leads nowhere"
                ));
            }
            let target =
                read_link(&entry.file).map_err(|e| format!("cannot read {path:?}: {e}"))?;
            if target.is_absolute() {
                walk = Walk::new(None)?;
            }
            let target = target.components().filter_map(|component| match component {
                Component::Normal(name) => Some(name.to_owned()),
                Component::ParentDir => Some("..".into()),
                _ => None,
            });
            names = target.collect();
            names.reverse();
        }
        Err("this is a directory".into())
    }

    pub(crate) fn path(&self) -> &Path {
        self.names.last().map_or(Path::new(""), PathBuf::as_path)
    }

    /// Opens exactly this file. The kernel checks the permissions again.
    pub(crate) fn open(&self, flags: libc::c_int) -> io::Result<OwnedFd> {
        let path = format!("/proc/self/fd/{}\0", self.file.as_raw_fd());
        let flags = flags | libc::O_CLOEXEC;
        // SAFETY: the path ends with a zero.
        let file = check(unsafe { libc::open(path.as_ptr().cast(), flags) })?;
        // SAFETY: it was just created and has no other owner.
        Ok(unsafe { OwnedFd::from_raw_fd(file as libc::c_int) })
    }
}

/// Whether only root can change this program, or also the user of this process without root: the file, and
/// every directory of its path. The program itself can be a link, and then this is also true for the place
/// to which it leads.
pub(crate) fn check_program(path: &Path) -> Result<(), String> {
    let node = Node::find(path)?;
    let (path, status) = (node.path(), node.status);
    // SAFETY: the call has no operands.
    let user = unsafe { libc::getuid() };
    if status.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(format!("{path:?} is not a regular file"));
    }
    if ![0, user].contains(&status.st_uid) || status.st_mode & 0o022 != 0 {
        return Err(format!("{path:?} can be changed by other users"));
    }
    Ok(())
}

fn read_link(link: &OwnedFd) -> io::Result<PathBuf> {
    let mut buffer = vec![0_u8; libc::PATH_MAX as usize];
    // SAFETY: the kernel writes at most the length of the buffer. The empty name means the link itself.
    let len = check(unsafe {
        libc::readlinkat(
            link.as_raw_fd(),
            c"".as_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    } as i64)?;
    buffer.truncate(len as usize);
    Ok(OsString::from_vec(buffer).into())
}
