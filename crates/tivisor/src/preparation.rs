//! What `tivisor run` does before everything else, so that less is left to misuse if a guest
//! takes over the process later (D-41, D-42).

use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use tivisor_common::process::close_other_descriptors;

/// How many arenas the C library uses. More of them let threads allocate at the same time, but
/// that made no difference for a VM (3.4 in docs/spec/05-isolation/02-design.md). With more than
/// one, a thread that frees memory can also open `/proc/sys/vm/overcommit_memory`.
const ARENAS: libc::c_int = 1;

/// The file that the path of an argument meant at the start. Files of arguments are only opened with
/// this.
///
/// A path can lead to an inherited descriptor in ways that [`close_inherited`] does not know. Its
/// number is then soon used for something else, for example the log, which must not become a disk.
#[derive(Debug)]
pub struct ArgumentFile {
    path: PathBuf,
    metadata: Metadata,
}

impl ArgumentFile {
    /// Finds the file. This must be called before [`close_inherited`].
    pub fn find(path: &Path) -> io::Result<Self> {
        Ok(Self {
            path: path.to_owned(),
            metadata: path.metadata()?,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether it is no directory, pipe or device.
    pub fn is_regular(&self) -> bool {
        self.metadata.is_file()
    }

    /// The path of the file itself, if the one of the argument has symbolic links. `None` if the file has
    /// no name, or nobody can find it out.
    pub fn real_path(&self) -> Option<PathBuf> {
        let found = self.find_again().ok()?;
        let path = std::fs::read_link(format!("/proc/self/fd/{}", found.file.as_raw_fd())).ok()?;
        // Pipes and other files without a name only have a description.
        path.is_absolute().then_some(path)
    }

    /// Finds the file again, to open it. If the path means another one now, that one is not even
    /// opened for access, so this has no effect on it.
    pub fn find_again(&self) -> io::Result<FoundFile> {
        let mut only_find = OpenOptions::new();
        only_find.read(true).custom_flags(libc::O_PATH);
        let file = only_find.open(&self.path)?;
        let metadata = file.metadata()?;
        if id(&metadata) != id(&self.metadata) {
            return Err(io::Error::other(
                "it became another file while TiVisor started\nhint: if somebody replaced the \
                 file at that moment, start the VM again. The path of an inherited descriptor \
                 has to be exactly /dev/fd/N or /proc/self/fd/N",
            ));
        }
        Ok(FoundFile { file, metadata })
    }

    /// Opens the file to read all of it once. `inherited` are the descriptors that
    /// [`close_inherited`] has returned.
    ///
    /// The descriptor itself is also used for a regular file that this process may not open, but
    /// has inherited open. So whoever has started it can keep it from opening files. Its position is
    /// not used, and does not change.
    ///
    /// A named pipe cannot be opened again if everybody who writes to it has ended: that waits for
    /// the next one. So the descriptor itself is used for it, with the flags that it has.
    pub fn open_input(&self, inherited: &[OwnedFd]) -> io::Result<Input> {
        let found = self.find_again()?;
        if found.metadata.file_type().is_fifo()
            && let Some(descriptor) = duplicate_inherited(&self.path, inherited)
        {
            let file = File::from(descriptor?);
            // The path can mean another pipe if `/dev` is an unusual one.
            if id(&file.metadata()?) == id(&found.metadata) {
                // Nobody would ever tell a read of this descriptor that there is no data.
                // SAFETY: the call has no memory operand.
                let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
                if flags < 0 {
                    return Err(io::Error::last_os_error());
                }
                if flags & libc::O_ACCMODE == libc::O_WRONLY {
                    return Err(io::Error::other(
                        "this is the end of a pipe that can only be written to",
                    ));
                }
                return Ok(file.into());
            }
        }
        match found.open(OpenOptions::new().read(true)) {
            Err(e) if is_refused(&e) && found.metadata.is_file() => {
                self.read_inherited(&found, inherited, e)
            }
            result => result.map(Input::from),
        }
    }

    /// Reads the file with the descriptor that the path means. `refused` is why it cannot be opened, which
    /// stays the error if there is no such descriptor.
    fn read_inherited(
        &self,
        found: &FoundFile,
        inherited: &[OwnedFd],
        refused: io::Error,
    ) -> io::Result<Input> {
        let Some(descriptor) = duplicate_inherited(&self.path, inherited) else {
            return Err(refused);
        };
        let file = File::from(descriptor?);
        if id(&file.metadata()?) != id(&found.metadata) {
            return Err(refused);
        }
        // The host only tells whether the descriptor can be read when that is tried.
        file.read_at(&mut [0], 0).map_err(|e| {
            io::Error::other(format!(
                "this process may not open it ({refused}), and cannot read it with the descriptor \
                 that it has inherited: {e}"
            ))
        })?;
        Ok(Input {
            file,
            position: Some(0),
        })
    }
}

/// Whether the host does not let this process open a file that is there.
pub fn is_refused(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM))
}

/// A file that is read once, from its beginning to its end.
#[derive(Debug)]
pub struct Input {
    file: File,
    /// Where to read next, if that must not be the position of the descriptor: others can have
    /// used it.
    position: Option<u64>,
}

impl Input {
    pub fn file(&self) -> &File {
        &self.file
    }
}

impl From<File> for Input {
    fn from(file: File) -> Self {
        Self {
            file,
            position: None,
        }
    }
}

impl Read for Input {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let Some(position) = &mut self.position else {
            return self.file.read(buffer);
        };
        let count = self.file.read_at(buffer, *position)?;
        *position += count as u64;
        Ok(count)
    }
}

/// What tells files apart that exist at the same time.
fn id(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

/// A file that cannot be replaced any more, but is not open for access yet.
#[derive(Debug)]
pub struct FoundFile {
    file: File,
    metadata: Metadata,
}

impl FoundFile {
    /// Of exactly the file that [`Self::open`] opens. A number of an inode can be used again for
    /// a file of another type, so what was known before does not count.
    pub fn metadata(&self) -> &Metadata {
        &self.metadata
    }

    pub fn open(&self, options: &OpenOptions) -> io::Result<File> {
        options.open(format!("/proc/self/fd/{}", self.file.as_raw_fd()))
    }

    /// Finds the entry `name` of this directory. A symbolic link is found itself, and not what it
    /// means.
    pub fn find_entry(&self, name: &str) -> io::Result<Self> {
        let mut only_find = OpenOptions::new();
        only_find
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW);
        let path = format!("/proc/self/fd/{}/{name}", self.file.as_raw_fd());
        let file = only_find.open(path)?;
        let metadata = file.metadata()?;
        Ok(Self { file, metadata })
    }
}

/// The descriptor that this path means, if it is one of this process. Shells give such paths for
/// `<(command)`.
pub fn descriptor_of(path: &Path) -> Option<RawFd> {
    let path = path.as_os_str().as_bytes();
    let directories: [&[u8]; 2] = [b"/dev/fd/", b"/proc/self/fd/"];
    let number = directories.iter().find_map(|d| path.strip_prefix(*d))?;
    str::from_utf8(number).ok()?.parse().ok()
}

/// A duplicate of the descriptor that this path means, if it is one of these or a standard stream.
fn duplicate_inherited(path: &Path, inherited: &[OwnedFd]) -> Option<io::Result<OwnedFd>> {
    let standard = [
        ("/dev/stdin", libc::STDIN_FILENO),
        ("/dev/stdout", libc::STDOUT_FILENO),
        ("/dev/stderr", libc::STDERR_FILENO),
    ];
    let number = match standard.iter().find(|(name, _)| path == *name) {
        Some(&(_, number)) => number,
        None => descriptor_of(path)?,
    };
    match number {
        libc::STDIN_FILENO => return Some(io::stdin().as_fd().try_clone_to_owned()),
        libc::STDOUT_FILENO => return Some(io::stdout().as_fd().try_clone_to_owned()),
        libc::STDERR_FILENO => return Some(io::stderr().as_fd().try_clone_to_owned()),
        _ => {}
    }
    let mut inherited = inherited.iter();
    let descriptor = inherited.find(|descriptor| descriptor.as_raw_fd() == number)?;
    Some(descriptor.try_clone())
}

/// Closes everything that whoever has started this process has left open, except for the standard
/// streams. This process does not need it, and it could be anything.
///
/// Returns the descriptors that `paths` mean, and those with the `numbers`, if they are open. They have
/// to stay open until everything was opened.
///
/// This must be called before the process opens anything or starts a thread.
pub fn close_inherited<'a>(
    paths: impl Iterator<Item = &'a Path>,
    numbers: impl Iterator<Item = RawFd>,
) -> io::Result<Vec<OwnedFd>> {
    let mut needed: Vec<_> = paths
        .filter_map(descriptor_of)
        .chain(numbers)
        .filter(|&number| number > libc::STDERR_FILENO)
        // SAFETY: the call has no memory operand.
        .filter(|&number| unsafe { libc::fcntl(number, libc::F_GETFD) } >= 0)
        .collect();
    needed.sort_unstable();
    needed.dedup();
    // SAFETY: they are open, each number is here once, and nothing else in this process knows
    // them.
    let kept = needed.iter().map(|&n| unsafe { OwnedFd::from_raw_fd(n) });
    let kept: Vec<_> = kept.collect();
    close_other_descriptors(&kept)?;
    Ok(kept)
}

/// Lets the C library use a fixed number of arenas. Otherwise it calculates one from the number of
/// CPUs, for which a thread opens a file while the VM runs.
///
/// If the user has chosen a number, that one is used. It is set here too, because the C library can
/// understand the same text in another way, and then calculate a number.
pub fn limit_arenas() {
    let variable = |name| std::env::var(name).unwrap_or_default();
    let chosen = chosen_arenas(&variable("MALLOC_ARENA_MAX"), &variable("GLIBC_TUNABLES"));
    // It only fails if there is no such setting.
    // SAFETY: the function changes nothing but settings of the allocator, under its lock.
    unsafe { libc::mallopt(libc::M_ARENA_MAX, chosen.unwrap_or(ARENAS)) };
}

/// The number of arenas that the variables of the C library set, if this can read it: decimal, or
/// hexadecimal with `0x`. Zero stands for the calculated one, so it does not count. As in the C
/// library, the second variable is more important, and the last number in it.
///
/// The C library reads some values in another way, for example with spaces or a zero at the start.
/// That only changes the number, because `mallopt` always gets one.
fn chosen_arenas(arena_max: &str, tunables: &str) -> Option<libc::c_int> {
    let number = |value: &str| {
        let number = match value.strip_prefix("0x") {
            Some(digits) => u64::from_str_radix(digits, 16),
            None => value.parse(),
        };
        let number = number.ok().filter(|&number| number > 0)?;
        Some(number.try_into().unwrap_or(libc::c_int::MAX))
    };
    let tunables = tunables.split(':');
    let values = tunables.filter_map(|t| t.strip_prefix("glibc.malloc.arena_max="));
    values.rev().find_map(number).or(number(arena_max))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_paths_of_descriptors_mean_one() {
        for (path, expected) in [
            ("/dev/fd/63", Some(63)),
            ("/proc/self/fd/3", Some(3)),
            ("/dev/fd/", None),
            ("/dev/fd/3/file", None),
            ("/dev/fd/99999999999", None),
            ("dev/fd/3", None),
            ("/dev/sda3", None),
        ] {
            assert_eq!(descriptor_of(path.as_ref()), expected, "{path}");
        }
    }

    #[test]
    fn a_limit_of_the_user_is_kept() {
        for (arena_max, tunables, expected) in [
            ("", "", None),
            ("0", "", None),
            ("x", "", None),
            ("2", "", Some(2)),
            ("08", "", Some(8)),
            ("99999999999", "", Some(libc::c_int::MAX)),
            ("", "glibc.malloc.arena_max=1", Some(1)),
            (
                "",
                "glibc.malloc.check=1:glibc.malloc.arena_max=0x10",
                Some(16),
            ),
            ("", "glibc.malloc.arena_max=0", None),
            ("", "glibc.malloc.arena_test=4", None),
            ("", "glibc.malloc.arena_max=8:bad", Some(8)),
            (
                "",
                "glibc.malloc.arena_max=1:glibc.malloc.arena_max=1=2",
                Some(1),
            ),
            (
                "",
                "glibc.malloc.arena_max=2:glibc.malloc.arena_max=3",
                Some(3),
            ),
            ("2", "glibc.malloc.arena_max=3", Some(3)),
            ("2", "glibc.malloc.arena_max=0", Some(2)),
        ] {
            let result = chosen_arenas(arena_max, tunables);
            assert_eq!(result, expected, "{arena_max:?} {tunables:?}");
        }
    }
}
