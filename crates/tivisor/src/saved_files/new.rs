//! Creates the files of a saved VM, so that a directory never has a part of one under the final
//! names.
//!
//! The data are first in files with other names. When both are complete, [`NewFiles::commit`] renames
//! the RAM, and then the state. Whoever finds a state therefore also finds the RAM of the same save,
//! wherever this program or the host has stopped.

use std::ffi::CString;
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use super::{RAM, STATE, use_unknown_files, without_later_save};

/// The names of the files before they are complete.
pub const PARTIAL_STATE: &str = "state.partial";
pub const PARTIAL_RAM: &str = "ram.partial";

/// Files that this process has created. They stay if this is dropped.
#[derive(Debug)]
pub struct NewFiles {
    path: PathBuf,
    directory: File,
    /// Whether this process has created it.
    is_new: bool,
    /// The directory that contains it. `None` if it cannot be read.
    parent: Option<File>,
    state: File,
    ram: File,
}

impl NewFiles {
    /// Creates both files, and the directory if it does not exist. The error is a message for the
    /// user, and then nothing was changed.
    pub fn create(path: &Path) -> Result<Self, String> {
        let failed = |e: io::Error| format!("cannot use the directory {path:?}: {e}");
        let is_new = match DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => true,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => false,
            Err(e) => return Err(failed(e)),
        };
        let result = Self::create_in(path, is_new);
        if result.is_err() && is_new {
            // It is empty, or somebody else uses it.
            let _ = fs::remove_dir(path);
        }
        result
    }

    fn create_in(path: &Path, is_new: bool) -> Result<Self, String> {
        let failed = |e: io::Error| format!("cannot use the directory {path:?}: {e}");
        let open = |path: &Path| {
            let mut options = OpenOptions::new();
            options.read(true).custom_flags(libc::O_DIRECTORY);
            options.open(path)
        };
        let directory = open(path).map_err(failed)?;
        // Already here, because without it a new directory could disappear with the host. The user can
        // also have created it just before. But that can be long ago, so it is no error then.
        let parent = match open(&entry(&directory, "..")) {
            Ok(parent) => Some(parent),
            Err(_) if !is_new => None,
            Err(e) => {
                return Err(format!(
                    "cannot read the directory that contains {path:?}, to store its new entry: {e}"
                ));
            }
        };
        for name in [PARTIAL_STATE, PARTIAL_RAM, STATE, RAM] {
            match find(&directory, name) {
                Ok(None) => {}
                Ok(Some(_)) => return Err(exists(path, name)),
                Err(e) => return Err(failed(e)),
            }
        }
        let create = |name| {
            // This neither opens a file that exists nor follows a link.
            let mut options = OpenOptions::new();
            options.write(true).create_new(true).mode(0o600);
            let file = options.open(entry(&directory, name));
            file.map_err(|e| match e.kind() {
                ErrorKind::AlreadyExists => exists(path, name),
                _ => format!("cannot create {:?}: {e}", path.join(name)),
            })
        };
        let state = create(PARTIAL_STATE)?;
        let ram = match create(PARTIAL_RAM) {
            Ok(ram) => ram,
            Err(error) => {
                let left = remove_own(&directory, &state, [PARTIAL_STATE]);
                return Err(match left.is_empty() {
                    true => error,
                    false => format!("{error}\n{:?} is left", path.join(PARTIAL_STATE)),
                });
            }
        };
        Ok(Self {
            path: path.to_owned(),
            directory,
            is_new,
            parent,
            state,
            ram,
        })
    }

    pub fn state(&self) -> BorrowedFd<'_> {
        self.state.as_fd()
    }

    pub fn ram(&self) -> BorrowedFd<'_> {
        self.ram.as_fd()
    }

    /// Gives the files their final names. Their content must be complete and flushed. After an
    /// error, any of the names can be there.
    pub fn commit(&self) -> io::Result<()> {
        self.rename(PARTIAL_RAM, RAM, &self.ram)?;
        // Otherwise the host could store the name of the state first.
        self.sync(&self.directory)?;
        self.rename(PARTIAL_STATE, STATE, &self.state)?;
        self.sync(&self.directory)?;
        if let Some(parent) = &self.parent {
            self.sync(parent)?;
        }
        step()?;
        // The user would not find them.
        match self.has_name() {
            true => Ok(()),
            false => Err(io::Error::other(format!(
                "{:?} is not the same directory any more. The files are still in the one that \
                 had this name before",
                self.path
            ))),
        }
    }

    /// Whether both files are still in the directory, each under one of its two names. Other programs
    /// can delete, move or replace them at any time, also just after this.
    pub fn are_there(&self) -> bool {
        let is_there = |file, names: [&str; 2]| {
            let mut names = names.into_iter();
            names.any(|name| is_own(&self.directory, name, file).unwrap_or(false))
        };
        is_there(&self.state, [STATE, PARTIAL_STATE]) && is_there(&self.ram, [RAM, PARTIAL_RAM])
    }

    /// Deletes what this process has created, whatever its name is now. Returns the names that are
    /// left, except for those of other files.
    #[must_use]
    pub fn remove(self) -> Vec<&'static str> {
        // The state first, so that the rest is never taken for a complete VM.
        let mut left = remove_own(&self.directory, &self.state, [STATE, PARTIAL_STATE]);
        left.extend(remove_own(&self.directory, &self.ram, [RAM, PARTIAL_RAM]));
        // Otherwise the secrets could come back with the host.
        let _ = self.directory.sync_all();
        if self.is_new && left.is_empty() && self.has_name() {
            // This fails if there is something else in it, which then stays.
            let _ = fs::remove_dir(&self.path);
        }
        left
    }

    /// Whether the path still means this directory.
    fn has_name(&self) -> bool {
        let (named, open) = (self.path.metadata(), self.directory.metadata());
        named.is_ok_and(|named| open.is_ok_and(|open| id(&named) == id(&open)))
    }

    fn rename(&self, from: &str, to: &str, file: &File) -> io::Result<()> {
        step()?;
        // The file could have been replaced or deleted since it was created.
        if !is_own(&self.directory, from, file)? {
            return Err(io::Error::other(format!(
                "{from:?} is not the file any more that this program has created"
            )));
        }
        let failed = |e: io::Error| io::Error::new(e.kind(), format!("cannot create {to:?}: {e}"));
        match rename_to_new(&self.directory, from, to) {
            // Some file systems cannot do this in one step.
            Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS)) => {
                if find(&self.directory, to)?.is_some() {
                    return Err(failed(ErrorKind::AlreadyExists.into()));
                }
                fs::rename(entry(&self.directory, from), entry(&self.directory, to)).map_err(failed)
            }
            result => result.map_err(failed),
        }
    }

    fn sync(&self, directory: &File) -> io::Result<()> {
        step()?;
        let result = directory.sync_all();
        result.map_err(|e| io::Error::new(e.kind(), format!("cannot store the names: {e}")))
    }
}

/// The message for a name that is there already.
fn exists(path: &Path, name: &str) -> String {
    let place = path.join(name);
    match name {
        PARTIAL_STATE | PARTIAL_RAM => format!(
            "{place:?} exists. It is from another save, which still runs or was interrupted. It can \
             contain keys and passwords of the guest\n\
             hint: use a new directory. If the VM of that other save still runs or is paused (the \
             same instance in tivisor status; a VM that was started again since then is another one), \
             wait until no save uses the file any more, save that VM again to a new directory, and \
             delete the files of the old save when the new one has ended with exit code 0 or 3. If that \
             VM has ended or failed, keep them: they can be complete, and then nothing else has the \
             memory of the guest. In this case, delete them only {}\n{}",
            without_later_save!(),
            use_unknown_files()
        ),
        _ => format!(
            "{place:?} exists, and nothing is written over a saved VM\nhint: use a new directory"
        ),
    }
}

/// The path of an entry of this directory, also if the directory gets another name.
fn entry(directory: &File, name: &str) -> PathBuf {
    format!("/proc/self/fd/{}/{name}", directory.as_raw_fd()).into()
}

/// What is there under this name. A link is not followed.
fn find(directory: &File, name: &str) -> io::Result<Option<Metadata>> {
    match entry(directory, name).symlink_metadata() {
        Ok(metadata) => Ok(Some(metadata)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn id(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

/// Whether this name means this file. The number of its inode is not used again while it is open.
fn is_own(directory: &File, name: &str, file: &File) -> io::Result<bool> {
    let own = id(&file.metadata()?);
    Ok(find(directory, name)?.is_some_and(|found| id(&found) == own))
}

/// Deletes these names if they mean this file. Returns those that are left.
fn remove_own<const N: usize>(
    directory: &File,
    file: &File,
    names: [&'static str; N],
) -> Vec<&'static str> {
    let is_left = |name: &&str| {
        let result = is_own(directory, name, file).and_then(|is_own| match is_own {
            true => fs::remove_file(entry(directory, name)),
            false => Ok(()),
        });
        result.is_err_and(|e| e.kind() != ErrorKind::NotFound)
    };
    names.into_iter().filter(is_left).collect()
}

/// Renames in one step, and only if there is nothing under the new name.
fn rename_to_new(directory: &File, from: &str, to: &str) -> io::Result<()> {
    #[cfg(test)]
    if tests::CANNOT_RENAME_TO_NEW.get() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let [from, to] = [from, to].map(|name| CString::new(name).expect("the names have no zero"));
    let directory = directory.as_raw_fd();
    // SAFETY: both names are valid strings.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            directory,
            from.as_ptr(),
            directory,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Comes before each step of [`NewFiles::commit`]. The tests let one of them fail.
fn step() -> io::Result<()> {
    #[cfg(test)]
    tests::step()?;
    Ok(())
}

#[cfg(test)]
mod tests;
