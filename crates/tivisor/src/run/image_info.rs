//! The information about the image of the firmware (`--firmware-info`; 10.1 in
//! `docs/spec/03-firmware-boot/06-variable-service.md`).
//!
//! It finds an image of the wrong kind. It does not protect the image.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use tivisor::firmware::info::{Info, check_with_variables, check_without_variables};

use super::{cannot_read, read_up_to};
use crate::preparation::{ArgumentFile, descriptor_of};

const NAME: &str = "--firmware-info";

/// Where the information is.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum InfoSource {
    /// The user has given this file, so it has to be there.
    Given(PathBuf),
    /// Next to the image, where `scripts/build-firmware.sh` writes it. An image that somebody else has
    /// built does not have it. If the path of the image is a symbolic link, the file can also be next to
    /// the image itself.
    NextToImage(PathBuf),
    /// Nobody knows: the image is an inherited descriptor, and has no name.
    Nowhere,
}

impl InfoSource {
    pub(super) fn new(image: &Path, given: Option<OsString>) -> Self {
        match given {
            Some(path) => Self::Given(path.into()),
            None if descriptor_of(image).is_some() => Self::Nowhere,
            None => Self::NextToImage(name_of_info(image.as_os_str())),
        }
    }

    /// The path that the user has given.
    pub(super) fn given(&self) -> Option<&Path> {
        match self {
            Self::Given(path) => Some(path),
            Self::NextToImage(_) | Self::Nowhere => None,
        }
    }

    /// Finds the file of this image, before the process closes what it has inherited. The error is a
    /// message for the user.
    pub(super) fn find(&self, image: &ArgumentFile) -> Result<InfoFile, String> {
        Ok(match self {
            Self::Given(path) => {
                let file = ArgumentFile::find(path).map_err(|e| cannot_read(NAME, path, &e))?;
                InfoFile::Given(file)
            }
            Self::NextToImage(path) => match find_next_to_image(path) {
                // Without a name, nobody can find the file. That is no error, as without the file.
                InfoFile::Missing => image.real_path().map_or(InfoFile::Missing, |image| {
                    find_next_to_image(&name_of_info(image.as_os_str()))
                }),
                found => found,
            },
            Self::Nowhere => InfoFile::Missing,
        })
    }
}

fn name_of_info(image: &OsStr) -> PathBuf {
    let mut path = image.to_owned();
    path.push(".info");
    path.into()
}

fn find_next_to_image(path: &Path) -> InfoFile {
    match ArgumentFile::find(path) {
        Ok(file) => InfoFile::NextToImage(file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => InfoFile::Missing,
        Err(e) => InfoFile::Unusable(cannot_use(path, &e.to_string())),
    }
}

/// [`InfoSource`] after the file was looked for.
#[derive(Debug)]
pub(super) enum InfoFile {
    Given(ArgumentFile),
    NextToImage(ArgumentFile),
    Missing,
    /// Why nobody can read it.
    Unusable(String),
}

impl InfoFile {
    /// Reads the file, but does not look at the content. The error is a message for the user.
    pub(super) fn read(&self, inherited: &[OwnedFd]) -> Result<InfoData, String> {
        let read = |file: &ArgumentFile| {
            // One byte more is enough to find out that it is too long.
            let limit = Info::MAX_LEN as u64;
            file.open_input(inherited)
                .and_then(|mut file| read_up_to(&mut file, limit))
        };
        Ok(match self {
            Self::Given(file) => {
                let path = file.path().to_owned();
                let data = read(file).map_err(|e| cannot_read(NAME, &path, &e))?;
                InfoData::Read { path, data }
            }
            Self::NextToImage(file) => {
                let path = file.path().to_owned();
                // Nobody has asked for this file, so the process must not wait for a pipe there.
                if !file.is_regular() {
                    return Ok(InfoData::Unusable(cannot_use(
                        &path,
                        "it is no regular file",
                    )));
                }
                match read(file) {
                    Ok(data) => InfoData::Read { path, data },
                    Err(e) => InfoData::Unusable(cannot_use(&path, &e.to_string())),
                }
            }
            Self::Missing => InfoData::Missing,
            Self::Unusable(reason) => InfoData::Unusable(reason.clone()),
        })
    }
}

fn cannot_use(path: &Path, reason: &str) -> String {
    format!("cannot read the information about the image of the firmware in {path:?}: {reason}")
}

/// What the file has. Nobody has looked at it yet.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum InfoData {
    Read { path: PathBuf, data: Vec<u8> },
    Missing,
    Unusable(String),
}

impl InfoData {
    /// What was read, or nothing.
    pub(super) fn data(&self) -> &[u8] {
        match self {
            Self::Read { data, .. } => data,
            Self::Missing | Self::Unusable(_) => &[],
        }
    }

    /// Checks the image for a VM that does not keep its UEFI variables. The error is a message for the
    /// user, and the value is a warning.
    pub(super) fn check_without_variables(&self, image: &[u8]) -> Result<Option<String>, String> {
        let (path, data) = match self {
            Self::Read { path, data } => (path, data),
            Self::Missing => return Ok(None),
            Self::Unusable(reason) => return Ok(Some(reason.clone())),
        };
        let describe = |problem| format!("{path:?}: {problem}");
        match check_without_variables(image, Some(data)) {
            Ok(warning) => Ok(warning.map(describe)),
            Err(problem) => Err(describe(problem)),
        }
    }

    /// The same for a VM that keeps them. Its image has to be the right one, or the VM would only seem to
    /// be protected, so there are no warnings.
    pub(super) fn check_with_variables(&self, image: &[u8]) -> Result<(), String> {
        let (path, data) = match self {
            Self::Read { path, data } => (Some(path), Some(&**data)),
            Self::Missing => (None, None),
            Self::Unusable(reason) => return Err(reason.clone()),
        };
        check_with_variables(image, data)
            .map(drop)
            .map_err(|problem| match path {
                Some(path) => format!("{path:?}: {problem}"),
                None => problem.to_string(),
            })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use tivisor_common::sha256::sha256;

    use super::*;

    struct Files(PathBuf);

    impl Files {
        fn new(name: &str) -> Self {
            let name = format!("tivisor-firmware-info-{name}-{}", std::process::id());
            let path = std::env::temp_dir().join(name);
            fs::create_dir(&path).unwrap();
            fs::write(path.join("image"), "image").unwrap();
            Self(path)
        }

        fn image(&self) -> PathBuf {
            self.0.join("image")
        }

        fn info(&self) -> PathBuf {
            self.0.join("image.info")
        }

        fn read(&self, image: &Path, given: Option<&Path>) -> Result<InfoData, String> {
            let given = given.map(|path| path.as_os_str().to_owned());
            let source = InfoSource::new(image, given);
            source.find(&ArgumentFile::find(image).unwrap())?.read(&[])
        }

        fn check(&self, given: Option<&Path>) -> Result<Option<String>, String> {
            self.read(&self.image(), given)?
                .check_without_variables(b"image")
        }
    }

    impl Drop for Files {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn info(kind: &str, image: &[u8]) -> String {
        let hash: String = sha256(image).iter().map(|b| format!("{b:02x}")).collect();
        let source = "0".repeat(40);
        format!(
            "tivisor-firmware-info 1\nkind {kind}\nedk2 {source}\noptions -D A\nsha256 {hash}\n"
        )
    }

    #[test]
    fn the_file_is_next_to_an_image_with_a_name() {
        let of = |image: &str, given: Option<&str>| {
            InfoSource::new(image.as_ref(), given.map(OsString::from))
        };
        assert_eq!(of("d/f", None), InfoSource::NextToImage("d/f.info".into()));
        assert_eq!(of("/dev/fd/5", None), InfoSource::Nowhere);
        for image in ["f", "/dev/fd/5"] {
            let source = of(image, Some("/dev/fd/6"));
            assert_eq!(source, InfoSource::Given("/dev/fd/6".into()));
        }
    }

    /// The table in 10.1.
    #[test]
    fn only_the_wrong_kind_prevents_a_start_without_variables() {
        let files = Files::new("kinds");
        assert_eq!(files.check(None), Ok(None));
        let missing = files.check(Some(&files.info())).unwrap_err();
        assert!(
            missing.starts_with("cannot read --firmware-info "),
            "{missing}"
        );

        for given in [None, Some(files.info())] {
            let given = given.as_deref();
            fs::write(files.info(), info("plain", b"image")).unwrap();
            assert_eq!(files.check(given), Ok(None));
            for (content, reason) in [
                (info("plain", b"other"), "about another image"),
                (info("variables", b"other"), "about another image"),
                (info("other", b"image"), "a format or a kind"),
                (info("plain", b"image") + "\n", "is damaged"),
                ("x".repeat(Info::MAX_LEN + 1), "is damaged"),
                (String::new(), "is damaged"),
            ] {
                fs::write(files.info(), content).unwrap();
                let warning = files.check(given).unwrap().unwrap();
                assert!(warning.contains(reason), "{warning}");
                assert!(warning.contains("image.info"), "{warning}");
            }
            fs::write(files.info(), info("variables", b"image")).unwrap();
            let error = files.check(given).unwrap_err();
            assert!(
                error.contains("needs a store for UEFI variables"),
                "{error}"
            );
        }
    }

    #[test]
    fn the_file_is_also_next_to_what_a_link_means() {
        let files = Files::new("link");
        fs::create_dir(files.0.join("links")).unwrap();
        let link = files.0.join("links/image");
        symlink(files.image(), &link).unwrap();
        let read = || files.read(&link, None).unwrap();
        assert_eq!(read(), InfoData::Missing);
        fs::write(files.info(), "next to the image").unwrap();
        let next_to_image = InfoData::Read {
            path: fs::canonicalize(files.info()).unwrap(),
            data: "next to the image".into(),
        };
        assert_eq!(read(), next_to_image);
        let path = files.0.join("links/image.info");
        fs::write(&path, "next to the link").unwrap();
        let data = "next to the link".into();
        assert_eq!(read(), InfoData::Read { path, data });
    }

    /// It can be any file, so it must not fill the memory.
    #[test]
    fn a_file_that_is_too_long_is_not_read_to_its_end() {
        let files = Files::new("long");
        let info = fs::File::create(files.info()).unwrap();
        info.set_len(1 << 40).unwrap();
        let read = files.read(&files.image(), None).unwrap();
        let InfoData::Read { data, .. } = read else {
            panic!("it can be read");
        };
        assert_eq!(data.len(), Info::MAX_LEN + 1);
    }

    /// Nobody has asked for it, so it cannot prevent a start that worked before.
    #[test]
    fn a_file_that_cannot_be_read_is_a_warning() {
        let files = Files::new("unreadable");
        fs::create_dir(files.info()).unwrap();
        let warning = files.check(None).unwrap().unwrap();
        assert!(warning.contains("it is no regular file"), "{warning}");
        files.check(Some(&files.info())).unwrap_err();
        fs::remove_dir(files.info()).unwrap();

        symlink(files.info(), files.info()).unwrap();
        let warning = files.check(None).unwrap().unwrap();
        assert!(warning.contains("symbolic links"), "{warning}");
        files.check(Some(&files.info())).unwrap_err();
        fs::remove_file(files.info()).unwrap();

        fs::write(files.info(), "").unwrap();
        fs::set_permissions(files.info(), fs::Permissions::from_mode(0o000)).unwrap();
        // Root can read everything.
        if fs::read(files.info()).is_err() {
            let warning = files.check(None).unwrap().unwrap();
            assert!(warning.contains("Permission denied"), "{warning}");
            files.check(Some(&files.info())).unwrap_err();
        }
    }
}
