//! Opens and locks the files of disks for `tivisor run`.
//!
//! That this process opens them itself is only for the time until there is a management API.
//! The VMM will then receive open descriptors, with the lock on them.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::PathBuf;

use tivisor::virtio::{Disk, DiskError, DiskOptions, WriteErrors};

use crate::preparation::{ArgumentFile, FoundFile};

/// Most threads for the I/O of all disks of a VM together. 30 disks with the default need 240, so
/// this refuses no VM without `io-threads`. What a stop has to wait for, the memory, and the number
/// of threads then stay about what they can be without it (D-36).
pub const MOST_IO_THREADS: usize = 256;

/// A disk on the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskArgument {
    pub path: PathBuf,
    pub kind: DiskKind,
    /// See [`DiskOptions::io_threads`].
    pub io_threads: usize,
}

/// What the guest can do with a disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskKind {
    /// The space that the file uses never shrinks.
    Writable,
    /// The guest can also give back space.
    WithDiscard,
    ReadOnly,
}

impl DiskArgument {
    /// The arguments that add a disk. The last two are short forms of the first one.
    pub const NAMES: [&str; 3] = [Self::WITH_OPTIONS, Self::WRITABLE, Self::READ_ONLY];
    const WITH_OPTIONS: &str = "--disk-with";
    const WRITABLE: &str = "--disk";
    const READ_ONLY: &str = "--read-only-disk";

    /// A disk without options.
    pub fn new(path: impl Into<PathBuf>, kind: DiskKind) -> Self {
        Self {
            path: path.into(),
            kind,
            io_threads: DiskOptions::default().io_threads,
        }
    }

    /// Reads the value of one of [`Self::NAMES`]. The error is a message for the user.
    pub fn parse(name: &str, value: OsString) -> Result<Self, String> {
        match name {
            Self::WITH_OPTIONS => {
                Self::with_options(&value).map_err(|problem| format!("{name} {value:?}: {problem}"))
            }
            Self::READ_ONLY => Ok(Self::new(value, DiskKind::ReadOnly)),
            _ => Ok(Self::new(value, DiskKind::Writable)),
        }
    }

    /// The file is the last option, so its name can contain anything.
    fn with_options(value: &OsStr) -> Result<Self, String> {
        let (mut discard, mut read_only, mut io_threads) = (false, false, None);
        let mut rest = value.as_bytes();
        let path = loop {
            if let Some(path) = rest.strip_prefix(b"file=") {
                break path;
            }
            let Some(end) = rest.iter().position(|&b| b == b',') else {
                return Err("file=FILE is missing; it has to be the last option".into());
            };
            let option = &rest[..end];
            rest = &rest[end + 1..];
            let is_new = match option {
                b"discard" => !std::mem::replace(&mut discard, true),
                b"read-only" => !std::mem::replace(&mut read_only, true),
                _ => match option.strip_prefix(b"io-threads=") {
                    Some(number) => io_threads
                        .replace(Self::parse_io_threads(number)?)
                        .is_none(),
                    None => {
                        return Err(format!("unknown option {:?}", OsStr::from_bytes(option)));
                    }
                },
            };
            if !is_new {
                let name = option.split(|&b| b == b'=').next().unwrap_or(option);
                return Err(format!(
                    "{} is given twice",
                    OsStr::from_bytes(name).display()
                ));
            }
        };
        if path.is_empty() {
            return Err("file= needs the path of a file".into());
        }
        let kind = match (read_only, discard) {
            (false, false) => DiskKind::Writable,
            (false, true) => DiskKind::WithDiscard,
            (true, false) => DiskKind::ReadOnly,
            (true, true) => {
                return Err(
                    "read-only and discard cannot be used together, because the guest can \
                            only give back space of a disk that it can write to"
                        .into(),
                );
            }
        };
        let mut disk = Self::new(OsStr::from_bytes(path), kind);
        disk.io_threads = io_threads.unwrap_or(disk.io_threads);
        Ok(disk)
    }

    fn parse_io_threads(number: &[u8]) -> Result<usize, String> {
        let possible = DiskOptions::IO_THREADS;
        // `parse` alone would accept a plus sign.
        str::from_utf8(number)
            .ok()
            .filter(|text| text.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|text| text.parse().ok())
            .filter(|number| possible.contains(number))
            .ok_or_else(|| {
                let (first, last) = possible.into_inner();
                format!(
                    "io-threads must be a whole number from {first} to {last}, not {:?}",
                    OsStr::from_bytes(number)
                )
            })
    }

    /// The argument and its value, in a form that a terminal can show.
    pub fn describe(&self) -> String {
        let mut options = match self.kind {
            DiskKind::Writable => "",
            DiskKind::WithDiscard => "discard,",
            DiskKind::ReadOnly => "read-only,",
        }
        .to_owned();
        let has_default_threads = self.io_threads == DiskOptions::default().io_threads;
        if !has_default_threads {
            options.push_str(&format!("io-threads={},", self.io_threads));
        }
        let path = &self.path;
        match self.kind {
            DiskKind::Writable if has_default_threads => format!("{} {path:?}", Self::WRITABLE),
            DiskKind::ReadOnly if has_default_threads => format!("{} {path:?}", Self::READ_ONLY),
            _ => format!("{} {options}file={path:?}", Self::WITH_OPTIONS),
        }
    }

    pub fn is_read_only(&self) -> bool {
        self.kind == DiskKind::ReadOnly
    }

    /// Finds the file for [`Self::open`]. The error is a message for the user.
    pub fn find(&self) -> Result<ArgumentFile, String> {
        ArgumentFile::find(&self.path).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound && self.seems_to_have_options() {
                self.failed(&format!(
                    "{e}\nhint: options only work with {0}, and file= has to be the last one: {0} \
                     OPTIONS,file=FILE",
                    Self::WITH_OPTIONS
                ))
            } else {
                self.failed(&e)
            }
        })
    }

    /// Whether the name of the file has something that looks like an option. A file can have such a
    /// name, so this is only for an explanation after an error.
    fn seems_to_have_options(&self) -> bool {
        let name = self.path.as_os_str().as_bytes();
        [&b",io-threads="[..], b",discard", b",read-only"]
            .iter()
            .any(|option| name.windows(option.len()).any(|part| part == *option))
    }

    fn failed(&self, error: &dyn std::fmt::Display) -> String {
        // The name can contain anything, so it is printed with quotes and without control
        // characters.
        format!("cannot use the disk {:?}: {error}", self.path)
    }

    /// Opens the disk. The error is a message for the user.
    pub fn open(&self, file: &ArgumentFile, write_errors: WriteErrors) -> Result<Disk, String> {
        let failed = |e: &dyn std::fmt::Display| self.failed(e);
        let file = open(file, self.is_read_only()).map_err(|e| match e.raw_os_error() {
            Some(libc::EINVAL) => failed(&format!(
                "{e}\nhint: the file system must support direct I/O (O_DIRECT)"
            )),
            Some(libc::EBUSY) => failed(&format!(
                "{e}\nhint: the host uses this block device, or another VM, or it is given twice"
            )),
            _ => failed(&e),
        })?;
        lock(&file, self.is_read_only()).map_err(|e| match e.raw_os_error() {
            Some(libc::EAGAIN | libc::EACCES) => failed(&if self.is_read_only() {
                "somebody else can write to it, probably another VM, or it is given twice"
            } else {
                "somebody else uses it, probably another VM, or it is given twice"
            }),
            _ => failed(&format!("cannot lock it: {e}")),
        })?;
        let options = DiskOptions {
            read_only: self.is_read_only(),
            discard: self.kind == DiskKind::WithDiscard,
            write_errors,
            io_threads: self.io_threads,
            ..DiskOptions::default()
        };
        Disk::new(file.into(), options).map_err(|e| match e {
            DiskError::Alignment { .. } => failed(&format!(
                "{e}\nhint: this command always uses blocks of 512 bytes, so the file has to be \
                 on a file system or device that allows them"
            )),
            _ => failed(&e),
        })
    }
}

fn open(file: &ArgumentFile, read_only: bool) -> io::Result<File> {
    open_found(&file.find_again()?, read_only)
}

fn open_found(file: &FoundFile, read_only: bool) -> io::Result<File> {
    let kind = file.metadata().file_type();
    let mut flags = libc::O_DIRECT;
    if kind.is_block_device() {
        // The lock below is not known to file systems that are mounted. This is.
        flags |= libc::O_EXCL;
    } else if !kind.is_file() {
        // Opening some others has an effect, or waits.
        return Err(io::Error::other(DiskError::NotADisk));
    }
    let mut options = OpenOptions::new();
    options.read(true).write(!read_only).custom_flags(flags);
    file.open(&options)
}

/// Locks the file for as long as it is open, also by I/O that is still in flight. Only
/// programs that ask for such a lock too notice it (S-J6).
fn lock(file: &File, read_only: bool) -> io::Result<()> {
    // SAFETY: all bytes of this structure can be zero. It then covers the whole file.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = if read_only {
        libc::F_RDLCK
    } else {
        libc::F_WRLCK
    } as libc::c_short;
    // SAFETY: the kernel only reads the structure.
    let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &lock) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::fs;

    use super::*;

    fn parse(value: impl AsRef<OsStr>) -> Result<DiskArgument, String> {
        DiskArgument::parse("--disk-with", value.as_ref().to_owned())
    }

    #[test]
    fn a_disk_can_have_options_and_any_file_name() {
        let disk = |path: &str, kind, io_threads| {
            Ok(DiskArgument {
                path: path.into(),
                kind,
                io_threads,
            })
        };
        for (value, expected, description) in [
            ("file=d", disk("d", DiskKind::Writable, 8), r#"--disk "d""#),
            (
                "read-only,file=d",
                disk("d", DiskKind::ReadOnly, 8),
                r#"--read-only-disk "d""#,
            ),
            (
                "discard,file=d",
                disk("d", DiskKind::WithDiscard, 8),
                r#"--disk-with discard,file="d""#,
            ),
            (
                "io-threads=64,discard,file=d",
                disk("d", DiskKind::WithDiscard, 64),
                r#"--disk-with discard,io-threads=64,file="d""#,
            ),
            (
                "read-only,io-threads=9,file=d",
                disk("d", DiskKind::ReadOnly, 9),
                r#"--disk-with read-only,io-threads=9,file="d""#,
            ),
            (
                "io-threads=08,file=a,discard,file=b = c",
                disk("a,discard,file=b = c", DiskKind::Writable, 8),
                r#"--disk "a,discard,file=b = c""#,
            ),
        ] {
            let result = parse(value);
            assert_eq!(result, expected, "{value}");
            assert_eq!(result.unwrap().describe(), description);
        }
        let odd = OsStr::from_bytes(b"discard,file=\xff,\n");
        let path = parse(odd).unwrap().path;
        assert_eq!(path.as_os_str().as_bytes(), b"\xff,\n");
        // The short forms have no options.
        for (name, kind) in [
            ("--disk", DiskKind::Writable),
            ("--read-only-disk", DiskKind::ReadOnly),
        ] {
            let result = DiskArgument::parse(name, "discard,file=d".into());
            assert_eq!(result, disk("discard,file=d", kind, 8));
        }
    }

    #[test]
    fn wrong_options_of_a_disk_are_errors() {
        let missing = "file=FILE is missing; it has to be the last option";
        let threads = "io-threads must be a whole number from 8 to 64, not ";
        for (value, expected) in [
            ("", missing),
            ("d", missing),
            ("discard", missing),
            ("discard,d", missing),
            ("discard,", missing),
            ("file", missing),
            ("file=", "file= needs the path of a file"),
            ("discard,file=", "file= needs the path of a file"),
            ("discard=on,file=d", r#"unknown option "discard=on""#),
            ("Discard,file=d", r#"unknown option "Discard""#),
            (",file=d", r#"unknown option """#),
            (
                "discard, read-only,file=d",
                r#"unknown option " read-only""#,
            ),
            ("io-threads,file=d", r#"unknown option "io-threads""#),
            ("discard,discard,file=d", "discard is given twice"),
            ("read-only,read-only,file=d", "read-only is given twice"),
            (
                "io-threads=8,io-threads=9,file=d",
                "io-threads is given twice",
            ),
            (
                "read-only,discard,file=d",
                "read-only and discard cannot be used together, because",
            ),
            ("io-threads=7,file=d", threads),
            ("io-threads=65,file=d", threads),
            ("io-threads=,file=d", threads),
            ("io-threads=+9,file=d", threads),
            ("io-threads=99999999999999999999,file=d", threads),
        ] {
            let error = parse(value).unwrap_err();
            let expected = format!("--disk-with {value:?}: {expected}");
            assert!(error.starts_with(&expected), "{error}");
        }
    }

    #[test]
    fn an_option_after_the_file_is_explained() {
        let hint = "\nhint: options only work with --disk-with, and file= has to be the last one: \
                    --disk-with OPTIONS,file=FILE";
        let directory = std::env::current_exe().unwrap();
        let directory = directory.parent().unwrap();
        let find = |name: &str| {
            let path = directory.join(format!("tivisor-{}-{name}", std::process::id()));
            let mut value = OsString::from("file=");
            value.push(&path);
            (parse(value).unwrap().find().map(|_| ()), path)
        };
        for (name, has_hint) in [
            ("d.raw,io-threads=64", true),
            ("d.raw,discard", true),
            ("d.raw,read-only", true),
            ("d.raw,discard,io-threads=64", true),
            ("d.raw", false),
            ("discard", false),
            ("d,io-threads", false),
        ] {
            let (result, path) = find(name);
            let mut expected =
                format!("cannot use the disk {path:?}: No such file or directory (os error 2)");
            if has_hint {
                expected.push_str(hint);
            }
            assert_eq!(result, Err(expected.clone()));
            // The same for the arguments that have no options at all.
            for argument in ["--disk", "--read-only-disk"] {
                let disk = DiskArgument::parse(argument, path.clone().into()).unwrap();
                assert_eq!(disk.find().map(|_| ()), Err(expected.clone()));
            }
            // A file can have any name, and another problem has nothing to do with it.
            fs::write(&path, b"").unwrap();
            let results = [name, &format!("{name}/d,discard")].map(|name| find(name).0);
            fs::remove_file(&path).unwrap();
            let [found, no_directory] = results;
            assert_eq!(found, Ok(()));
            let error = no_directory.unwrap_err();
            assert!(error.ends_with("Not a directory (os error 20)"), "{error}");
        }
    }

    /// A new file can have the number of a removed one. So a pipe can be in the place of the file
    /// that the path meant at the start. Opening it can wait forever.
    #[test]
    fn a_pipe_that_is_found_again_is_not_opened() {
        let name = format!("tivisor-replaced-{}", std::process::id());
        let path = std::env::current_exe().unwrap().with_file_name(name);
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: the name is a valid string.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let found = ArgumentFile::find(&path).and_then(|file| file.find_again());
        fs::remove_file(&path).unwrap();
        // For writing too, so that a wrong attempt would succeed and not wait.
        let error = open_found(&found.unwrap(), false).unwrap_err();
        assert_eq!(error.to_string(), DiskError::NotADisk.to_string());
    }
}
