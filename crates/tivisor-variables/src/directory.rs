//! The directory of a store: the names in it, and the operations of the host (6.1).

use std::ffi::{CString, OsStr};
use std::fmt;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::{Duration, Instant};

use tivisor_common::generation::GenerationNumber;
use tivisor_common::landlock::Ruleset;
use tivisor_common::open_file::status;
use tivisor_common::seccomp::{Allowed, Argument};

use crate::content::MAX_LEN;

/// How often a lock is tried.
const INTERVAL: Duration = Duration::from_millis(10);

/// What the name of a file says about its generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// It is in use, or was before.
    Valid,
    /// It is only in use if the ownership record says so.
    Prepared,
    /// Its content was damaged. It is only kept for people.
    Broken,
}

/// A name of a file that this program creates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Name {
    /// The next file, while it is written.
    Writing,
    /// A generation.
    Generation(GenerationNumber, Kind),
}

const WRITING: &str = "writing";
const KINDS: [(Kind, &str); 3] = [
    (Kind::Valid, ".valid"),
    (Kind::Prepared, ".prepared"),
    (Kind::Broken, ".broken"),
];

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Writing => write!(f, "{WRITING}"),
            Self::Generation(GenerationNumber { owner, sequence }, kind) => {
                let end = match kind {
                    Kind::Valid => ".valid",
                    Kind::Prepared => ".prepared",
                    Kind::Broken => ".broken",
                };
                write!(f, "{owner:016x}-{sequence:016x}{end}")
            }
        }
    }
}

/// What a name in the directory can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Parsed {
    Known(Name),
    /// It ends like the name of a generation, but has no correct number. It could be the newest one.
    Strange,
    /// It has nothing to do with this program.
    Unknown,
}

impl Name {
    pub(crate) fn parse(name: &[u8]) -> Parsed {
        if name == WRITING.as_bytes() {
            return Parsed::Known(Self::Writing);
        }
        for (kind, end) in KINDS {
            let Some(number) = name.strip_suffix(end.as_bytes()) else {
                continue;
            };
            let known = number_of(number).map(|number| Self::Generation(number, kind));
            // Only what this program writes. Other digits could be a second name of the same number.
            return match known {
                Some(known) if known.to_string().as_bytes() == name => Parsed::Known(known),
                // Nobody uses these files, so a strange name does no harm.
                _ if kind == Kind::Broken => Parsed::Unknown,
                _ => Parsed::Strange,
            };
        }
        Parsed::Unknown
    }

    fn to_c(self) -> CString {
        CString::new(self.to_string()).expect("the names have no zeros")
    }
}

fn number_of(text: &[u8]) -> Option<GenerationNumber> {
    let (owner, sequence) = str::from_utf8(text).ok()?.split_once('-')?;
    let [owner, sequence] = [owner, sequence].map(|digits| u64::from_str_radix(digits, 16).ok());
    Some(GenerationNumber {
        owner: owner.filter(|owner| *owner != 0)?,
        sequence: sequence?,
    })
}

/// Why the content of a file could not be read.
#[derive(Debug)]
pub enum LoadError {
    /// The file is there, but cannot have a generation, or the disk has lost it.
    Damaged(String),
    /// Other people can change the file, or it belongs to one of them. The content is not known.
    Access,
    /// It may work the next time.
    Io(io::Error),
}

/// What the store does with files. Each function is one operation of the host, as far as it matters
/// when the process or the host stops. Tests replace them.
pub trait Files {
    /// An open file that is written.
    type File;

    /// All names except `.` and `..`, but stops soon after `max`.
    fn names(&self, max: usize) -> io::Result<Vec<Vec<u8>>>;
    /// Reads a file, but not much more than [`MAX_LEN`] bytes.
    fn load(&self, name: Name) -> Result<Vec<u8>, LoadError>;
    /// Creates [`Name::Writing`], which must not exist.
    fn create(&self) -> io::Result<Self::File>;
    /// Writes all data to an empty file.
    fn write(&self, file: &Self::File, data: &[u8]) -> io::Result<()>;
    /// Returns when the content of the file is on the disk.
    fn sync(&self, file: &Self::File) -> io::Result<()>;
    /// Changes a name, in one step. Fails with `AlreadyExists` instead of replacing a file.
    fn rename(&self, from: Name, to: Name) -> io::Result<()>;
    /// Removes a file.
    fn remove(&self, name: Name) -> io::Result<()>;
    /// Returns when the names in the directory are on the disk.
    fn sync_names(&self) -> io::Result<()>;
    /// Nobody needs the files any more, and everything that was stored is on the disk. So the next start
    /// can use them.
    fn release(&self) {}
}

/// An open directory. All names are relative to it, so that everything stays together if the path
/// means something else later.
#[derive(Debug)]
pub struct Directory {
    file: File,
    /// The user of this process.
    user: libc::uid_t,
    /// Another process has the same open directory, and with it the lock.
    is_shared: bool,
}

/// What a message says about a wrong owner or wrong permissions. It names no commands: as root, `chmod`
/// and `chown` follow links that the owner of the store can have put there. The steps avoid that.
pub(crate) const ACCESS_STEPS: &str = "\"If the owner or the permissions of the store are wrong\" in \
                                       docs/uefi-variables.md has the steps";

/// Why a directory cannot be a store.
#[derive(Debug)]
pub enum DirectoryError {
    /// It could not be opened. It is never created here, because the path can be wrong.
    Io(io::Error),
    /// The name of a new directory could not be written to the disk.
    Parent(io::Error),
    /// Other people have access to it, or it belongs to one of them.
    Access {
        /// The user of this process.
        user: u32,
        /// To whom it belongs.
        owner: u32,
        /// Its permissions.
        mode: u32,
    },
}

impl From<io::Error> for DirectoryError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl fmt::Display for DirectoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "cannot open the directory with the UEFI variables: {e}"),
            Self::Parent(e) => write!(
                f,
                "cannot write the name of the directory for the UEFI variables to the disk: {e}"
            ),
            Self::Access { user, owner, mode } => write!(
                f,
                "only user {user} may have access to the directory with the UEFI variables, but it \
                 belongs to user {owner} and has the permissions {mode:03o}. {ACCESS_STEPS}"
            ),
        }
    }
}

impl std::error::Error for DirectoryError {}

impl Directory {
    /// Opens a directory that exists, and checks who has access to it.
    pub fn open(path: &Path) -> Result<Self, DirectoryError> {
        // SAFETY: the call has no operands. Only here, because the process has no restrictions yet.
        Self::open_for(path, unsafe { libc::geteuid() })
    }

    /// Opens a directory for a new store. Somebody has just created it, so its name may not survive a
    /// loss of power yet, and the store would be lost with it. Only before the process is restricted.
    pub fn open_new(path: &Path) -> Result<Self, DirectoryError> {
        let directory = Self::open(path)?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY;
        let parent = directory.open_file(c"..", flags);
        directory.sync_name(parent)?;
        Ok(directory)
    }

    /// Returns when the name of the directory is on the disk.
    pub(crate) fn sync_name(&self, parent: io::Result<File>) -> Result<(), DirectoryError> {
        let parent = match self.is_mounted() {
            // The name `..` leads to where it is mounted, and not to the directory that has its name.
            Ok(true) => Ok(None),
            Ok(false) => match parent {
                Ok(parent) => Ok(Some(parent)),
                // The user may use names in it, but not read it.
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(None),
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        };
        let synced = parent.and_then(|parent| match parent {
            Some(parent) => parent.sync_all(),
            // The whole file system. This takes longer, and also fails for other files.
            // SAFETY: the call has no memory operand.
            None => check(unsafe { libc::syncfs(self.descriptor()) }),
        });
        synced.map_err(DirectoryError::Parent)
    }

    /// Whether something is mounted here, for example another directory (a bind mount).
    fn is_mounted(&self) -> io::Result<bool> {
        // SAFETY: zeros are a valid value of this type.
        let mut status: libc::statx = unsafe { std::mem::zeroed() };
        // SAFETY: the name ends with a zero, and the kernel writes only to `status`.
        check(unsafe {
            libc::statx(
                self.descriptor(),
                c"".as_ptr(),
                libc::AT_EMPTY_PATH,
                0,
                &raw mut status,
            )
        })?;
        Ok(status.stx_attributes & libc::STATX_ATTR_MOUNT_ROOT as u64 != 0)
    }

    fn open_for(path: &Path, user: libc::uid_t) -> Result<Self, DirectoryError> {
        let mut options = OpenOptions::new();
        options.read(true).custom_flags(libc::O_DIRECTORY);
        let check = |metadata: &Metadata| {
            let mode = metadata.mode() & 0o7777;
            match metadata.uid() != user || mode & 0o077 != 0 {
                true => Err(DirectoryError::Access {
                    user,
                    owner: metadata.uid(),
                    mode,
                }),
                false => Ok(()),
            }
        };
        let file = match options.open(path) {
            Ok(file) => file,
            // Root may have copied it back. That needs another message than an error of the host.
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                if let Ok(metadata) = fs::metadata(path) {
                    check(&metadata)?;
                }
                return Err(e.into());
            }
            Err(e) => return Err(e.into()),
        };
        check(&file.metadata()?)?;
        Ok(Self {
            file,
            user,
            is_shared: false,
        })
    }

    /// Also allows what a store needs. Everything is relative to the directory that is open. The kernel
    /// follows names with `..` and whole paths too, and the flags are not restricted. So this is only for
    /// a process whose files are restricted in another way.
    pub fn add_calls(&self, allowed: &mut Allowed) {
        let directory = self.file.as_raw_fd();
        let here = |index| Argument::Is(index, directory as u32);
        allowed.add(libc::SYS_openat, [here(0)]);
        let keep = Argument::Is(4, libc::RENAME_NOREPLACE);
        allowed.add(libc::SYS_renameat2, [here(0), here(2), keep]);
        allowed.add(libc::SYS_unlinkat, [here(0), Argument::Is(2, 0)]);
        for call in [
            libc::SYS_getdents64,
            libc::SYS_fstat,
            libc::SYS_pread64,
            libc::SYS_pwrite64,
            libc::SYS_fsync,
            libc::SYS_flock,
        ] {
            allowed.add(call, []);
        }
    }

    /// Allows to change what is in the directory, and nothing outside of it.
    pub(crate) fn allow_changes(&self, files: &mut Ruleset) -> io::Result<()> {
        files.allow_list(&self.file)?;
        files.allow_replace(&self.file)
    }

    /// The lock is not removed any more when this is dropped, only by [`Files::release`], or when all
    /// processes with this open directory have ended or closed it. For a parent whose children use the
    /// store one after the other, so that nobody else gets it between two of them.
    pub(crate) fn share_lock(&mut self) {
        self.is_shared = true;
    }

    /// The descriptor, for the restrictions of the process.
    pub fn descriptor(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    /// Locks the directory itself. An earlier process can still be about to end, so this tries again
    /// until `deadline`. Returns whether nobody else has it.
    ///
    /// The kernel removes the lock at the end of the process, however it ends. If the directory is
    /// shared, that is the end of the last process that has it. Each of them gets the lock at once if
    /// another one of them has it, because it belongs to the open directory.
    pub(crate) fn lock(&self, deadline: Instant) -> io::Result<bool> {
        loop {
            // SAFETY: the call has no memory operand.
            let result = unsafe { libc::flock(self.descriptor(), libc::LOCK_EX | libc::LOCK_NB) };
            match check(result) {
                Ok(()) => return Ok(true),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            std::thread::sleep(left.min(INTERVAL));
        }
    }

    /// Opens a file for this process only. Symbolic links are refused, and opening never waits.
    fn open_file(&self, name: &std::ffi::CStr, flags: libc::c_int) -> io::Result<File> {
        let flags = flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        let mode: libc::mode_t = 0o600;
        // SAFETY: the name ends with a zero.
        let fd = unsafe { libc::openat(self.descriptor(), name.as_ptr(), flags, mode) };
        check(fd)?;
        // SAFETY: the descriptor is new, so nobody else owns it.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) }.into())
    }
}

impl Directory {
    /// Without a lock, this does nothing.
    fn unlock(&self) {
        // SAFETY: the call has no memory operand.
        unsafe { libc::flock(self.descriptor(), libc::LOCK_UN) };
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        // Closing is not enough if a child has a copy of the descriptor.
        if !self.is_shared {
            self.unlock();
        }
    }
}

/// Whether an error is about this file, and not about the whole process or host.
fn is_damage(e: &io::Error) -> bool {
    let errors = [
        // A symbolic link, and a socket.
        libc::ELOOP,
        libc::ENXIO,
        // The disk or the file system has lost it.
        libc::EIO,
        libc::EUCLEAN,
        libc::EBADMSG,
        libc::ENODATA,
    ];
    e.raw_os_error().is_some_and(|e| errors.contains(&e))
}

impl From<io::Error> for LoadError {
    fn from(e: io::Error) -> Self {
        match is_damage(&e) {
            true => Self::Damaged(e.to_string()),
            false => Self::Io(e),
        }
    }
}

impl Files for Directory {
    type File = File;

    fn names(&self, max: usize) -> io::Result<Vec<Vec<u8>>> {
        // A descriptor of its own, because the kernel remembers the position.
        let directory = self.open_file(c".", libc::O_RDONLY | libc::O_DIRECTORY)?;
        let mut names = Vec::new();
        let mut buffer = vec![0_u8; 32 << 10];
        while names.len() <= max {
            // SAFETY: the kernel writes at most `buffer.len()` bytes to `buffer`.
            let len = unsafe {
                libc::syscall(
                    libc::SYS_getdents64,
                    directory.as_raw_fd(),
                    buffer.as_mut_ptr(),
                    buffer.len(),
                )
            };
            let len = usize::try_from(len).map_err(|_| io::Error::last_os_error())?;
            if len == 0 {
                break;
            }
            let mut entries = &buffer[..len];
            while !entries.is_empty() {
                let (name, rest) = next_entry(entries)
                    .ok_or_else(|| io::Error::other("the kernel returned a strange directory"))?;
                if name != b"." && name != b".." {
                    names.push(name.to_vec());
                }
                entries = rest;
            }
        }
        Ok(names)
    }

    fn load(&self, name: Name) -> Result<Vec<u8>, LoadError> {
        let file = match self.open_file(&name.to_c(), libc::O_RDONLY) {
            // It belongs to somebody else, for example because root has copied it back.
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Err(LoadError::Access),
            result => result?,
        };
        let status = status(&file)?;
        if status.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(LoadError::Damaged("it is not a regular file".into()));
        }
        // A second name (a hard link) is allowed. Whoever can write there owns the file, and could do
        // the same here.
        if status.st_uid != self.user || status.st_mode & 0o022 != 0 {
            return Err(LoadError::Access);
        }
        // One byte more, so that it is known to be too long.
        let len = status.st_size.cast_unsigned().min(MAX_LEN as u64 + 1);
        Ok(read_up_to(len as usize, |data, at| file.read_at(data, at))?)
    }

    fn create(&self) -> io::Result<File> {
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
        self.open_file(&Name::Writing.to_c(), flags)
    }

    fn write(&self, file: &File, data: &[u8]) -> io::Result<()> {
        file.write_all_at(data, 0)
    }

    fn sync(&self, file: &File) -> io::Result<()> {
        file.sync_all()
    }

    fn rename(&self, from: Name, to: Name) -> io::Result<()> {
        let [from, to] = [from, to].map(Name::to_c);
        // SAFETY: both names end with a zero.
        check(unsafe {
            libc::renameat2(
                self.descriptor(),
                from.as_ptr(),
                self.descriptor(),
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        })
    }

    fn remove(&self, name: Name) -> io::Result<()> {
        // SAFETY: the name ends with a zero.
        check(unsafe { libc::unlinkat(self.descriptor(), name.to_c().as_ptr(), 0) })
    }

    fn sync_names(&self) -> io::Result<()> {
        self.file.sync_all()
    }

    fn release(&self) {
        self.unlock();
    }
}

/// Reads until the end of the file, but at most `len` bytes. One call can return less.
fn read_up_to(
    len: usize,
    mut read_at: impl FnMut(&mut [u8], u64) -> io::Result<usize>,
) -> io::Result<Vec<u8>> {
    let mut data = vec![0; len];
    let mut read = 0;
    while read < data.len() {
        match read_at(&mut data[read..], read as u64) {
            Ok(0) => break,
            Ok(len) => read += len,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    data.truncate(read);
    Ok(data)
}

/// The name of the first entry of `getdents64`, and the other entries.
fn next_entry(entries: &[u8]) -> Option<(&[u8], &[u8])> {
    // Inode, position, length of the entry, and type.
    const LEN_AT: usize = 16;
    const NAME_AT: usize = 19;
    let len: [u8; 2] = entries.get(LEN_AT..LEN_AT + 2)?.try_into().ok()?;
    let (entry, rest) = entries.split_at_checked(u16::from_ne_bytes(len).into())?;
    let name = entry.get(NAME_AT..)?.split(|byte| *byte == 0).next()?;
    (!name.is_empty()).then_some((name, rest))
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A name that somebody else has chosen, for messages.
pub(crate) fn printable(name: &[u8]) -> String {
    format!("{:?}", OsStr::from_bytes(name))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::tests::files::TestDirectory;

    /// Without root, a test cannot make a file of another user. So it changes who asks.
    #[test]
    fn everything_belongs_to_the_user() {
        let test = TestDirectory::new();
        let set_mode = |path: &Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(&test.0, 0o700);
        let mut directory = Directory::open(&test.0).unwrap();
        let other = directory.user + 1;
        let result = Directory::open_for(&test.0, other);
        assert!(matches!(result, Err(DirectoryError::Access { user, .. }) if user == other));

        let number = GenerationNumber {
            owner: 1,
            sequence: 1,
        };
        let name = Name::Generation(number, Kind::Valid);
        let path = test.0.join(name.to_string());
        fs::write(&path, "x").unwrap();
        set_mode(&path, 0o600);
        assert_eq!(directory.load(name).unwrap(), b"x");
        directory.user = other;
        assert!(matches!(directory.load(name), Err(LoadError::Access)));

        // What root has copied back cannot even be opened. A mode without any access is the same.
        let is_root = other == 1;
        if !is_root {
            set_mode(&path, 0);
            assert!(matches!(directory.load(name), Err(LoadError::Access)));
            set_mode(&test.0, 0);
            let result = Directory::open_for(&test.0, other);
            assert!(matches!(
                result,
                Err(DirectoryError::Access { mode: 0, .. })
            ));
            set_mode(&test.0, 0o700);
        }
    }

    #[test]
    fn no_file_is_replaced_and_errors_of_the_disk_are_seen() {
        let test = TestDirectory::new();
        let mut directory = Directory::open(&test.0).unwrap();
        directory.create().unwrap();
        let again = directory.create().unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::AlreadyExists);
        directory.sync_names().unwrap();
        // The kernel cannot write this device to any disk.
        directory.file = File::open("/dev/null").unwrap();
        assert!(directory.sync_names().is_err());
    }

    /// Only these say that a file is damaged. After any other error, the next attempt can work.
    #[test]
    fn errors_of_a_file_are_not_errors_of_the_host() {
        let damage = [
            libc::ELOOP,
            libc::ENXIO,
            libc::EIO,
            libc::EUCLEAN,
            libc::EBADMSG,
            libc::ENODATA,
        ];
        for error in 1..134 {
            let is_damaged = match LoadError::from(io::Error::from_raw_os_error(error)) {
                LoadError::Damaged(_) => true,
                LoadError::Io(e) => {
                    assert_eq!(e.raw_os_error(), Some(error));
                    false
                }
                LoadError::Access => panic!("{error}"),
            };
            assert_eq!(is_damaged, damage.contains(&error), "{error}");
        }
    }

    #[test]
    fn a_file_is_read_in_parts() {
        let interrupted = || Err(io::Error::from_raw_os_error(libc::EINTR));
        let content: Vec<u8> = (0..100).collect();
        for (len, expected) in [(100, 100), (60, 60), (200, 100), (0, 0)] {
            let mut calls = 0;
            let data = read_up_to(len, |data, at| {
                calls += 1;
                if calls % 2 == 1 {
                    return interrupted();
                }
                let rest = &content[at as usize..];
                let len = data.len().min(rest.len()).min(7);
                data[..len].copy_from_slice(&rest[..len]);
                Ok(len)
            });
            assert_eq!(data.unwrap(), content[..expected]);
        }
        let failed = read_up_to(9, |_, at| match at {
            0 => Ok(4),
            _ => Err(io::Error::from_raw_os_error(libc::EIO)),
        });
        assert_eq!(failed.unwrap_err().raw_os_error(), Some(libc::EIO));
    }

    /// No other program that this process starts may keep the lock.
    #[test]
    fn a_program_that_is_started_gets_no_descriptor() {
        let test = TestDirectory::new();
        let directory = Directory::open(&test.0).unwrap();
        let file = directory.create().unwrap();
        for fd in [directory.descriptor(), file.as_raw_fd()] {
            // SAFETY: the call has no memory operand.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert_eq!(flags, libc::FD_CLOEXEC);
        }
    }
}
