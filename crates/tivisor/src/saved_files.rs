//! The files of a saved VM. A directory has the data of one save.
//!
//! This is the only place where the commands agree about the names. The formats of the files are in
//! `docs/spec/01-vm-execution/04-saved-state.md`.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use tivisor::saved::{SavedState, SavedStateError};
use tivisor_common::open_file::{identity, status};

use crate::preparation::{ArgumentFile, FoundFile};
use tivisor::received;

mod new;
pub use new::NewFiles;

/// Everything except for the RAM ([`tivisor::saved::SavedState`]).
pub const STATE: &str = "state";
/// The RAM.
pub const RAM: &str = "ram";

/// When nobody needs files any more that a save has left without their names. Both follow "only". These
/// are macros, so that the help of the command can use the same words. The first one gets the words that
/// tell the instance: a VM that was started again from the same disks is another one. A save with
/// another exit code can have files that are not complete. The help also gives the space between the two
/// lines of its text.
macro_rules! after_later_save {
    ($instance:literal) => {
        $crate::saved_files::after_later_save!($instance, " ")
    };
    ($instance:literal, $space:literal) => {
        concat!(
            "when a later save of the same VM (",
            $instance,
            "),",
            $space,
            "which began after the save of these files, has ended with exit code 0 or 3"
        )
    };
}
/// The same if there is no such save, and the VM cannot be saved again or does not exist any more.
macro_rules! without_later_save {
    () => {
        $crate::saved_files::without_later_save!(" ")
    };
    ($space:literal) => {
        concat!(
            "when a restored VM has continued from them, or when you do not need the memory of the guest",
            $space,
            "any more"
        )
    };
}
pub(crate) use {after_later_save, without_later_save};

/// How the user can do the last step of a save.
pub const GIVE_NAMES: &str = "move ram.partial to the name ram, and run sync ram . in its directory. \
     Then do the same with state.partial and state. At the end, run sync .. there, so that the \
     directory itself is stored. If one of the two .partial files is missing, it has its name \
     already and only needs the sync. Never overwrite another file: if one has the name ram or \
     state, move both files to a new directory on the same file system, and do all of this \
     there";
/// The warning if nobody knows what has happened after a save that can be complete.
pub const MAY_BE_OLD: &str = "the VM can have run after the save. Then the files do not fit any more to its \
     disks, or to copies of them from after the save. If the VM has ended, and you do not know that \
     it has not run, do not use the files: start it from its original disks with tivisor run";

/// How to use files of a save that nobody has seen the end of. The VM of that save must have ended. The
/// warning is the first, because `tivisor saved show` does not find out whether the VM has run.
pub fn use_unknown_files() -> String {
    format!(
        "warning: {MAY_BE_OLD}\n\
         hint: only if the VM has ended, and you know that it has not run after the save: \
         {GIVE_NAMES}. Then tivisor restore continues the VM at once. It refuses files that are not \
         complete, but does not find every change of the disks"
    )
}

/// The error for an argument that begins with `-` and has no meaning. It is not taken for a directory,
/// because it is usually a mistake.
pub fn unknown_argument(argument: &OsStr) -> String {
    if argument == "--" {
        return "unknown argument \"--\"; it does not separate arguments here. If the name of the \
                directory begins with \"-\", write \"./\" before it"
            .into();
    }
    let path = Path::new(".").join(argument);
    format!("unknown argument {argument:?}; write {path:?} if this is the directory")
}

/// Where the files of a saved VM are, as the user has written it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SavedSource {
    Directory(PathBuf),
    /// The process has inherited them.
    Descriptors {
        ram: RawFd,
        state: RawFd,
    },
}

/// Follows "the saved VM".
impl fmt::Display for SavedSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // The name can contain anything.
            Self::Directory(path) => write!(f, "in {path:?}"),
            Self::Descriptors { ram, state } => {
                write!(f, "of {} ram-fd={ram},state-fd={state}", Self::NAME)
            }
        }
    }
}

impl SavedSource {
    /// The argument for the descriptors.
    pub const NAME: &str = "--saved-with";

    /// Combines the two forms. The error is a message for the user.
    pub fn new(directory: Option<OsString>, descriptors: Option<OsString>) -> Result<Self, String> {
        match (directory.filter(|path| !path.is_empty()), descriptors) {
            (Some(directory), None) => Ok(Self::Directory(directory.into())),
            (None, Some(value)) => Self::parse(&value)
                .map_err(|problem| format!("{} {value:?}: {problem}", Self::NAME)),
            (Some(directory), Some(_)) => Err(format!(
                "{} and the directory {directory:?} are both a saved VM; give only one of them",
                Self::NAME
            )),
            (None, None) => Err("the directory with the saved VM is missing".into()),
        }
    }

    fn parse(value: &OsStr) -> Result<Self, String> {
        let (mut ram, mut state) = (None, None);
        for option in value.as_bytes().split(|&b| b == b',') {
            let (place, name, number) = if let Some(number) = option.strip_prefix(b"ram-fd=") {
                (&mut ram, "ram-fd", number)
            } else if let Some(number) = option.strip_prefix(b"state-fd=") {
                (&mut state, "state-fd", number)
            } else {
                let option = OsStr::from_bytes(option);
                return Err(format!(
                    "write ram-fd=M,state-fd=N; there is no option {option:?}"
                ));
            };
            let number = received::parse_number(number).ok_or_else(|| {
                format!(
                    "{name}= needs the number of a descriptor that is not a standard stream (0 to \
                     2), and not {:?}",
                    OsStr::from_bytes(number)
                )
            })?;
            if place.replace(number).is_some() {
                return Err(format!("{name} is given twice"));
            }
        }
        match (ram, state) {
            (Some(ram), Some(state)) => Ok(Self::Descriptors { ram, state }),
            (None, _) => Err("ram-fd=M is missing".into()),
            (_, None) => Err("state-fd=N is missing".into()),
        }
    }

    /// The directory that this process opens.
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Directory(path) => Some(path),
            Self::Descriptors { .. } => None,
        }
    }

    /// The numbers of the descriptors that this process has inherited for the files.
    pub fn descriptors(&self) -> impl Iterator<Item = RawFd> {
        let numbers = match *self {
            Self::Directory(_) => [None, None],
            Self::Descriptors { ram, state } => [Some(ram), Some(state)],
        };
        numbers.into_iter().flatten()
    }

    /// Finds the directory for [`Self::open`], if this process has to open it. The error is a message for
    /// the user.
    pub fn find(&self) -> Result<Option<ArgumentFile>, String> {
        let find = |path| ArgumentFile::find(path).map(Some);
        let found = self.path().map_or(Ok(None), find);
        found.map_err(|e| format!("cannot use the saved VM {self}: {e}"))
    }

    /// Opens the files, or takes the inherited ones. Their content is not read. `directory` is what
    /// [`Self::find`] has found, and `inherited` are the descriptors that were not closed. The error is a
    /// message for the user.
    pub fn open(
        &self,
        directory: Option<&ArgumentFile>,
        inherited: &[OwnedFd],
    ) -> Result<SavedFiles, String> {
        match (self, directory) {
            (Self::Descriptors { ram, state }, _) => SavedFiles::receive(inherited, *ram, *state)
                .map_err(|e| format!("cannot use the saved VM {self}: {e}")),
            (Self::Directory(_), Some(directory)) => SavedFiles::open(directory),
            (Self::Directory(_), None) => unreachable!("the directory was found before"),
        }
    }
}

/// The files, open for reading.
#[derive(Debug)]
pub struct SavedFiles {
    /// Only for [`Self::read_state`].
    state: File,
    pub ram: File,
}

impl SavedFiles {
    /// Opens the files in this directory. Their content is not read. The error is a message for the
    /// user.
    ///
    /// Both are in the same directory, even if somebody replaces it in between.
    pub fn open(directory: &ArgumentFile) -> Result<Self, String> {
        let path = directory.path();
        let failed = |e: io::Error| format!("cannot use the saved VM in {path:?}: {e}");
        let found = directory.find_again().map_err(failed)?;
        if !found.metadata().is_dir() {
            return Err(failed(io::Error::other("this is not a directory")));
        }
        let open = |name| {
            open_entry(&found, name)
                .map_err(|e| format!("cannot read {:?} of the saved VM: {e}", path.join(name)))
        };
        Ok(Self {
            state: open(STATE)?,
            ram: open(RAM)?,
        })
    }

    /// The same with files that somebody else has opened. Which one is the RAM is only known later, from
    /// their content.
    fn receive(inherited: &[OwnedFd], ram: RawFd, state: RawFd) -> Result<Self, String> {
        let receive = |name, number| {
            receive_file(inherited, number).map_err(|e| format!("{name}={number}: {e}"))
        };
        let (ram, ram_identity) = receive("ram-fd", ram)?;
        let (state, state_identity) = receive("state-fd", state)?;
        if ram_identity == state_identity {
            return Err("both descriptors are for the same file".into());
        }
        Ok(Self { state, ram })
    }

    /// Reads the state. This has to come after the restrictions of the process, because the content
    /// can come from somebody else.
    pub fn read_state(&self) -> Result<SavedState, SavedStateError> {
        #[cfg(test)]
        crate::run::defects::before_state();
        SavedState::read_from_file(&self.state)
    }
}

fn open_entry(directory: &FoundFile, name: &str) -> io::Result<File> {
    let file = directory.find_entry(name)?;
    let kind = file.metadata().file_type();
    if kind.is_symlink() {
        // The two files could then belong to different saves.
        return Err(io::Error::other(
            "it is a symbolic link, which is not allowed here",
        ));
    }
    if !kind.is_file() {
        // Opening some others has an effect, or waits.
        return Err(io::Error::other("it is not a regular file"));
    }
    file.open(OpenOptions::new().read(true))
}

/// The file, and what tells whether another one is the same.
fn receive_file(inherited: &[OwnedFd], number: RawFd) -> io::Result<(File, (u64, u64))> {
    let file = received::duplicate(inherited, number)?;
    let flags = received::flags(file.as_fd())?;
    if flags & libc::O_PATH != 0 {
        return Err(io::Error::other(received::ONLY_A_NAME));
    }
    let status = status(&file)?;
    if status.st_mode & libc::S_IFMT != libc::S_IFREG {
        // Reading some others waits, or has an effect.
        return Err(io::Error::other("this is not a regular file"));
    }
    // A program that takes this process over could change what the user still has.
    if flags & libc::O_ACCMODE != libc::O_RDONLY {
        return Err(io::Error::other(
            "the file must be open for reading, and not for writing",
        ));
    }
    Ok((file.into(), identity(&status)))
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::fs;
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{OpenOptionsExt, symlink};

    use super::*;

    /// A directory that is deleted at the end.
    struct Directory(PathBuf);

    impl Directory {
        fn new(name: &str) -> Self {
            let name = format!("tivisor-saved-files-{name}-{}", std::process::id());
            let path = std::env::temp_dir().join(name);
            fs::create_dir(&path).unwrap();
            for name in [STATE, RAM] {
                fs::write(path.join(name), name).unwrap();
            }
            Self(path)
        }

        fn open(&self) -> Result<SavedFiles, String> {
            SavedFiles::open(&ArgumentFile::find(&self.0).unwrap())
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_pipe(path: &Path) {
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: the name is a valid string.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }

    #[test]
    fn each_file_has_its_name() {
        let directory = Directory::new("names");
        let link = directory.0.join("link");
        symlink(&directory.0, &link).unwrap();
        // The directory itself can be found through a link.
        for path in [&directory.0, &link] {
            let mut files = SavedFiles::open(&ArgumentFile::find(path).unwrap()).unwrap();
            for (file, expected) in [(&mut files.state, STATE), (&mut files.ram, RAM)] {
                let mut text = String::new();
                file.read_to_string(&mut text).unwrap();
                assert_eq!(text, expected);
            }
        }
    }

    /// Opening a pipe would wait for a writer, without an end.
    #[test]
    fn only_regular_files_are_opened() {
        type Replace = fn(&Path);
        let replacements: [(Replace, &str); 4] = [
            (|_| {}, "No such file"),
            (
                |path| symlink("/dev/null", path).unwrap(),
                "a symbolic link",
            ),
            (|path| fs::create_dir(path).unwrap(), "not a regular file"),
            (make_pipe, "not a regular file"),
        ];
        for (i, (replace, message)) in replacements.into_iter().enumerate() {
            for name in [STATE, RAM] {
                let directory = Directory::new(&format!("{name}-{i}"));
                let path = directory.0.join(name);
                fs::remove_file(&path).unwrap();
                replace(&path);
                let error = directory.open().unwrap_err();
                assert!(
                    error.starts_with(&format!("cannot read {path:?}")),
                    "{error}"
                );
                assert!(error.contains(message), "{error}");
            }
        }
    }

    #[test]
    fn a_saved_vm_is_either_a_directory_or_two_descriptors() {
        let new = |directory: Option<&str>, value: Option<&str>| {
            SavedSource::new(directory.map(Into::into), value.map(Into::into))
        };
        for value in ["ram-fd=3,state-fd=14", "state-fd=14,ram-fd=3"] {
            let source = new(None, Some(value)).unwrap();
            let expected = SavedSource::Descriptors { ram: 3, state: 14 };
            assert_eq!(source, expected);
            assert_eq!(source.descriptors().collect::<Vec<_>>(), [3, 14]);
            assert_eq!(source.path(), None);
            let text = "of --saved-with ram-fd=3,state-fd=14";
            assert_eq!(source.to_string(), text);
            // An empty directory is as none.
            assert_eq!(new(Some(""), Some(value)).unwrap(), expected);
        }
        let source = new(Some("d\n"), None).unwrap();
        assert_eq!(source.path(), Some(Path::new("d\n")));
        assert_eq!(source.descriptors().count(), 0);
        assert_eq!(source.to_string(), "in \"d\\n\"");

        let error = new(Some("d"), Some("ram-fd=3,state-fd=4")).unwrap_err();
        assert!(error.contains("give only one of them"), "{error}");
        for directory in [None, Some("")] {
            let error = new(directory, None).unwrap_err();
            assert_eq!(error, "the directory with the saved VM is missing");
        }
        for (value, message) in [
            ("", "there is no option \"\""),
            ("fd=3", "there is no option \"fd=3\""),
            ("ram-fd=3,state-fd=4,", "there is no option \"\""),
            ("ram-fd=3", "state-fd=N is missing"),
            ("state-fd=3", "ram-fd=M is missing"),
            ("ram-fd=3,ram-fd=4", "ram-fd is given twice"),
            ("state-fd=3,state-fd=3", "state-fd is given twice"),
            ("ram-fd=2,state-fd=3", "ram-fd= needs the number"),
            ("ram-fd=3,state-fd=+4", "state-fd= needs the number"),
            ("ram-fd=3,state-fd=", "state-fd= needs the number"),
        ] {
            let error = new(None, Some(value)).unwrap_err();
            let start = format!("--saved-with {value:?}: ");
            assert!(error.starts_with(&start), "{error}");
            assert!(error.contains(message), "{value}: {error}");
        }
    }

    #[test]
    fn only_two_files_that_cannot_be_changed_are_received() {
        let directory = Directory::new("received");
        let open = |options: &mut OpenOptions, name: &str| -> OwnedFd {
            options.open(directory.0.join(name)).unwrap().into()
        };
        let read = || OpenOptions::new().read(true).clone();
        let good = || [open(&mut read(), RAM), open(&mut read(), STATE)];
        let receive = |files: [OwnedFd; 2]| {
            let [ram, state] = files.each_ref().map(AsRawFd::as_raw_fd);
            let error = SavedFiles::receive(&files, ram, state).map(|files| {
                for (mut file, expected) in [(files.ram, RAM), (files.state, STATE)] {
                    let mut text = String::new();
                    file.read_to_string(&mut text).unwrap();
                    assert_eq!(text, expected);
                }
            });
            (error, ram, state)
        };
        assert_eq!(receive(good()).0, Ok(()));

        make_pipe(&directory.0.join("pipe"));
        fs::create_dir(directory.0.join("directory")).unwrap();
        fs::hard_link(directory.0.join(RAM), directory.0.join("link")).unwrap();
        type Open = fn(&mut OpenOptions) -> &mut OpenOptions;
        let same: Open = |options| options;
        let cases: [(&str, Open, &str); 5] = [
            (
                "pipe",
                |o| o.custom_flags(libc::O_NONBLOCK),
                "not a regular",
            ),
            ("directory", same, "not a regular"),
            ("", |o| o.custom_flags(libc::O_PATH), "only names a file"),
            ("", |o| o.write(true), "and not for writing"),
            ("", |o| o.read(false).append(true), "and not for writing"),
        ];
        for (name, options, message) in cases {
            for (at, own_name) in [RAM, STATE].into_iter().enumerate() {
                let mut files = good();
                let name = if name.is_empty() { own_name } else { name };
                files[at] = open(options(&mut read()), name);
                let (result, ram, state) = receive(files);
                let error = result.unwrap_err();
                let (kind, number) = [("ram-fd", ram), ("state-fd", state)][at];
                let start = format!("{kind}={number}: ");
                assert!(error.starts_with(&start), "{error}");
                assert!(error.contains(message), "{name}: {error}");
            }
        }
        // A duplicate, the same file opened again, and another name of it.
        for name in [RAM, "link"] {
            let files = [open(&mut read(), RAM), open(&mut read(), name)];
            let error = receive(files).0.unwrap_err();
            assert_eq!(error, "both descriptors are for the same file");
        }
        let files = good();
        let [ram, state] = files.each_ref().map(AsRawFd::as_raw_fd);
        for (at, name) in [(0, "state-fd"), (1, "ram-fd")] {
            let error = SavedFiles::receive(&files[at..=at], ram, state).unwrap_err();
            assert!(error.starts_with(name), "{error}");
            assert!(error.ends_with("this descriptor is not open"), "{error}");
        }
    }

    #[test]
    fn a_file_is_no_directory() {
        let directory = Directory::new("file");
        let file = ArgumentFile::find(&directory.0.join(STATE)).unwrap();
        let error = SavedFiles::open(&file).unwrap_err();
        assert!(error.ends_with("this is not a directory"), "{error}");
    }
}
