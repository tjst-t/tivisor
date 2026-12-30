//! The files of a saved VM. A directory has the data of one save.
//!
//! This is the only place where the commands agree about the names. The formats of the files are in
//! `docs/spec/01-vm-execution/04-saved-state.md`.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

use tivisor::saved::{SavedState, SavedStateError};

use crate::preparation::{ArgumentFile, FoundFile};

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

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::fs;
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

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
    fn a_file_is_no_directory() {
        let directory = Directory::new("file");
        let file = ArgumentFile::find(&directory.0.join(STATE)).unwrap();
        let error = SavedFiles::open(&file).unwrap_err();
        assert!(error.ends_with("this is not a directory"), "{error}");
    }
}
