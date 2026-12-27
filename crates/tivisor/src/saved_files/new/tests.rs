use std::cell::Cell;
use std::io::{Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};

use super::*;
use crate::preparation::ArgumentFile;
use crate::saved_files::SavedFiles;

thread_local! {
    /// How many steps work before one fails.
    static STEPS: Cell<usize> = const { Cell::new(usize::MAX) };
    pub(super) static CANNOT_RENAME_TO_NEW: Cell<bool> = const { Cell::new(false) };
}

/// A rename and a flush for each file, a flush of the parent, and a look at the directory.
const ALL_STEPS: usize = 6;

pub(super) fn step() -> io::Result<()> {
    let left = STEPS.get();
    if left == 0 {
        return Err(io::Error::other("this step fails"));
    }
    STEPS.set(left - 1);
    Ok(())
}

/// A directory that is deleted at the end.
struct Directory(PathBuf);

impl Directory {
    fn new(name: &str) -> Self {
        let name = format!("tivisor-new-files-{name}-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn saved(&self) -> PathBuf {
        self.0.join("saved")
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn names(path: &Path) -> Vec<String> {
    let names = fs::read_dir(path).unwrap();
    let mut names: Vec<_> = names
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Creates the files, and writes what a save would write.
fn create(path: &Path) -> NewFiles {
    let files = NewFiles::create(path).unwrap();
    (&files.state).write_all(b"the state").unwrap();
    (&files.ram).write_all(b"the RAM").unwrap();
    files
}

/// Reads both files as a restore does.
fn read(path: &Path) -> Result<(String, String), String> {
    let argument = ArgumentFile::find(path).map_err(|e| e.to_string())?;
    let SavedFiles { mut state, mut ram } = SavedFiles::open(&argument)?;
    let mut texts = (String::new(), String::new());
    state.read_to_string(&mut texts.0).unwrap();
    ram.read_to_string(&mut texts.1).unwrap();
    Ok(texts)
}

#[test]
fn complete_files_get_their_names_and_nobody_else_can_read_them() {
    for (i, cannot_rename_to_new) in [false, true].into_iter().enumerate() {
        CANNOT_RENAME_TO_NEW.set(cannot_rename_to_new);
        let directory = Directory::new(&format!("complete-{i}"));
        let path = directory.saved();
        let files = create(&path);
        assert_eq!(names(&path), [PARTIAL_RAM, PARTIAL_STATE]);
        assert!(read(&path).is_err());
        files.commit().unwrap();
        assert_eq!(names(&path), [RAM, STATE]);
        assert_eq!(read(&path), Ok(("the state".into(), "the RAM".into())));
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o7777;
        // The umask can only take rights away from these.
        assert_eq!(mode(&path) & !0o700, 0);
        for name in [STATE, RAM] {
            assert_eq!(mode(&path.join(name)) & !0o600, 0);
        }
    }
    CANNOT_RENAME_TO_NEW.set(false);
}

/// If the process or the host ends between two steps, the rest is either complete or no saved VM.
#[test]
fn a_part_is_never_taken_for_a_saved_vm() {
    for is_new in [false, true] {
        for steps in 0..ALL_STEPS {
            let directory = Directory::new(&format!("part-{is_new}-{steps}"));
            let path = directory.saved();
            if !is_new {
                fs::create_dir(&path).unwrap();
            }
            let files = create(&path);
            STEPS.set(steps);
            files.commit().unwrap_err();
            assert_eq!(STEPS.replace(usize::MAX), 0);
            // The state is the third step. It must not come before the RAM is stored.
            let expected: &[&str] = match steps {
                0 => &[PARTIAL_RAM, PARTIAL_STATE],
                1 | 2 => &[RAM, PARTIAL_STATE],
                _ => &[RAM, STATE],
            };
            assert_eq!(names(&path), expected, "{steps}");
            assert_eq!(read(&path).is_ok(), steps >= 3, "{steps}");

            // After an error, all of it can be deleted, also what has its final name.
            assert!(files.remove().is_empty());
            assert_eq!(path.exists(), !is_new);
            if !is_new {
                assert!(names(&path).is_empty());
            }
        }
        let directory = Directory::new(&format!("all-{is_new}"));
        let path = directory.saved();
        if !is_new {
            fs::create_dir(&path).unwrap();
        }
        let files = create(&path);
        STEPS.set(ALL_STEPS);
        files.commit().unwrap();
        assert_eq!(STEPS.replace(usize::MAX), 0, "there are no other steps");
    }
}

/// Without these, the names of complete files could be gone after a power failure of the host.
#[test]
fn a_directory_that_cannot_be_flushed_is_an_error() {
    for is_parent in [false, true] {
        let directory = Directory::new(&format!("flush-{is_parent}"));
        let path = directory.saved();
        let mut files = create(&path);
        // The kernel refuses to flush through such a descriptor. Everything else works.
        let open = |path: &Path| {
            let mut options = OpenOptions::new();
            options.read(true).custom_flags(libc::O_PATH);
            options.open(path).unwrap()
        };
        let expected: &[&str] = match is_parent {
            false => {
                files.directory = open(&path);
                &[RAM, PARTIAL_STATE]
            }
            true => {
                files.parent = Some(open(&directory.0));
                &[RAM, STATE]
            }
        };
        let error = files.commit().unwrap_err().to_string();
        assert!(error.contains("cannot store the names"), "{error}");
        assert_eq!(names(&path), expected);
    }
}

#[test]
fn what_exists_is_not_changed() {
    type Make = fn(&Path);
    let makes: [Make; 4] = [
        |path| fs::write(path, "old").unwrap(),
        |path| fs::create_dir(path).unwrap(),
        |path| symlink("/dev/null", path).unwrap(),
        // It would create the file in another place.
        |path| symlink("../target", path).unwrap(),
    ];
    for (i, make) in makes.into_iter().enumerate() {
        for name in [STATE, RAM, PARTIAL_STATE, PARTIAL_RAM] {
            let directory = Directory::new(&format!("exists-{i}-{name}"));
            let path = directory.saved();
            fs::create_dir(&path).unwrap();
            let entry = path.join(name);
            make(&entry);
            let before = entry.symlink_metadata().unwrap();
            let error = NewFiles::create(&path).unwrap_err();
            assert!(error.contains(&format!("{entry:?} exists")), "{error}");
            let is_partial = name.ends_with(".partial");
            assert_eq!(error.contains("keys and passwords"), is_partial, "{error}");
            assert_eq!(names(&path), [name]);
            assert_eq!(names(&directory.0), ["saved"]);
            assert_eq!(id(&entry.symlink_metadata().unwrap()), id(&before));
        }
    }
}

/// Another process can use the directory at the same time.
#[test]
fn only_the_own_files_are_renamed_and_deleted() {
    for cannot_rename_to_new in [false, true] {
        CANNOT_RENAME_TO_NEW.set(cannot_rename_to_new);
        for name in [STATE, RAM] {
            let directory = Directory::new(&format!("other-{cannot_rename_to_new}-{name}"));
            let path = directory.saved();
            let files = create(&path);
            fs::write(path.join(name), "other").unwrap();
            let error = files.commit().unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AlreadyExists, "{error}");
            assert!(files.remove().is_empty());
            // Also the RAM that has already had its final name.
            assert_eq!(names(&path), [name]);
            assert_eq!(fs::read(path.join(name)).unwrap(), b"other");
        }
        for name in [PARTIAL_STATE, PARTIAL_RAM] {
            let directory = Directory::new(&format!("replaced-{cannot_rename_to_new}-{name}"));
            let path = directory.saved();
            let files = create(&path);
            fs::remove_file(path.join(name)).unwrap();
            fs::write(path.join(name), "other").unwrap();
            files.commit().unwrap_err();
            assert!(files.remove().is_empty());
            assert_eq!(names(&path), [name]);
        }
    }
    CANNOT_RENAME_TO_NEW.set(false);
}

/// The user is told that both are complete only if this finds them.
#[test]
fn the_files_are_found_wherever_the_names_have_stopped() {
    for steps in 0..=ALL_STEPS {
        let directory = Directory::new(&format!("found-{steps}"));
        let path = directory.saved();
        let files = create(&path);
        STEPS.set(steps);
        let _ = files.commit();
        STEPS.set(usize::MAX);
        assert!(files.are_there(), "{steps}");
        // The names are still those of this directory.
        let moved = directory.0.join("moved");
        fs::rename(&path, &moved).unwrap();
        assert!(files.are_there(), "{steps}");
        for name in names(&moved) {
            let entry = moved.join(&name);
            let other = directory.0.join("other");
            fs::rename(&entry, &other).unwrap();
            assert!(!files.are_there(), "{steps}: {name} is gone");
            fs::write(&entry, "other").unwrap();
            assert!(!files.are_there(), "{steps}: {name} is another file");
            fs::rename(&other, &entry).unwrap();
            assert!(files.are_there(), "{steps}");
        }
        fs::remove_dir_all(&moved).unwrap();
        assert!(!files.are_there(), "{steps}");
    }
}

#[test]
fn a_directory_is_only_deleted_if_it_is_new_and_empty() {
    let directory = Directory::new("deleted");
    let path = directory.saved();
    assert!(create(&path).remove().is_empty());
    assert!(!path.exists());

    let files = create(&path);
    fs::write(path.join("note"), "").unwrap();
    assert!(files.remove().is_empty());
    assert_eq!(names(&path), ["note"]);
    fs::remove_file(path.join("note")).unwrap();

    assert!(create(&path).remove().is_empty());
    assert!(path.exists(), "it was there before");
    fs::remove_dir(&path).unwrap();

    // Somebody has put another one there.
    let files = create(&path);
    let moved = directory.0.join("moved");
    fs::rename(&path, &moved).unwrap();
    fs::create_dir(&path).unwrap();
    let error = files.commit().unwrap_err().to_string();
    assert!(error.contains("not the same directory"), "{error}");
    assert!(files.remove().is_empty());
    assert!(path.exists());
    assert!(names(&moved).is_empty());
}

#[test]
fn a_place_that_cannot_be_used_is_not_changed() {
    let directory = Directory::new("place");
    let missing = directory.0.join("missing");
    let error = NewFiles::create(&missing.join("saved")).unwrap_err();
    assert!(error.contains("No such file"), "{error}");
    assert!(!missing.exists());

    let file = directory.0.join("file");
    fs::write(&file, "old").unwrap();
    let error = NewFiles::create(&file).unwrap_err();
    assert!(error.contains("Not a directory"), "{error}");
    assert_eq!(fs::read(&file).unwrap(), b"old");

    // Entries can be added to this one, but nobody can store that.
    // SAFETY: the call has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        let set_mode = |mode| fs::set_permissions(&directory.0, fs::Permissions::from_mode(mode));
        set_mode(0o300).unwrap();
        let new = NewFiles::create(&directory.saved()).map(drop);
        let exists = directory.saved().exists();
        fs::create_dir(directory.0.join("old")).unwrap();
        let old = NewFiles::create(&directory.0.join("old")).map(|files| files.commit().is_ok());
        set_mode(0o700).unwrap();
        let error = new.unwrap_err();
        assert!(
            error.contains("cannot read the directory that contains"),
            "{error}"
        );
        assert!(!exists);
        assert_eq!(old, Ok(true), "it was not created here");
    }
}
