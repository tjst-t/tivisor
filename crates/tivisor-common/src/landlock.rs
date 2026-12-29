//! Landlock, with which a thread gives up access to files and to the network.
//!
//! What is open already stays usable. The names and numbers are those of `linux/landlock.h`.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr;

use crate::check;

/// The oldest version that knows everything below. The oldest supported kernel has a newer one.
const ABI: libc::c_long = 5;

/// `LANDLOCK_ACCESS_FS_WRITE_FILE`.
const WRITE_FILE: u64 = 1 << 1;
/// `LANDLOCK_ACCESS_FS_READ_FILE`.
const READ_FILE: u64 = 1 << 2;
/// `LANDLOCK_ACCESS_FS_READ_DIR`.
const LIST: u64 = 1 << 3;
/// `LANDLOCK_ACCESS_FS_REMOVE_FILE`.
const REMOVE_FILE: u64 = 1 << 5;
/// `LANDLOCK_ACCESS_FS_MAKE_REG`.
const CREATE_FILE: u64 = 1 << 8;
/// All of `LANDLOCK_ACCESS_FS_*` until this version: execute, write, read, list, remove and create
/// files of every kind, link or rename them into another directory, change their size, and use the
/// operations of devices.
const FILES: u64 = (1 << 16) - 1;
/// `LANDLOCK_ACCESS_NET_BIND_TCP` and `LANDLOCK_ACCESS_NET_CONNECT_TCP`.
const NETWORK: u64 = 0b11;

/// The version that the host supports. An error if that is not enough.
pub fn version() -> io::Result<libc::c_long> {
    /// `LANDLOCK_CREATE_RULESET_VERSION`.
    const GET_VERSION: libc::c_uint = 1;
    let nothing = ptr::null::<libc::c_void>();
    let create = libc::SYS_landlock_create_ruleset;
    // SAFETY: the call has no memory operand with this flag.
    match unsafe { libc::syscall(create, nothing, 0_usize, GET_VERSION) } {
        -1 => Err(io::Error::last_os_error()),
        version if version < ABI => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("ABI {version} is too old"),
        )),
        version => Ok(version),
    }
}

/// Allows nothing that opens, creates or removes a file, nor TCP, except for what was added.
#[derive(Debug)]
pub struct Ruleset(OwnedFd);

impl Ruleset {
    /// For a host with a sufficient [`version`].
    pub fn new() -> io::Result<Self> {
        /// `struct landlock_ruleset_attr`.
        #[repr(C)]
        struct Attributes {
            files: u64,
            network: u64,
        }
        let attributes = Attributes {
            files: FILES,
            network: NETWORK,
        };
        // SAFETY: the kernel only reads the structure, which has the given size.
        let result = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &attributes,
                size_of_val(&attributes),
                0,
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the descriptor was just created and has no other owner. The kernel closes it
        // if the process executes another program.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(result as libc::c_int) }))
    }

    /// Allows to remove files in this directory and below, but not directories. There is no rule
    /// for a single file.
    pub fn allow_remove(&mut self, directory: &File) -> io::Result<()> {
        self.allow(directory, REMOVE_FILE)
    }

    /// Allows to read, write, create, replace and remove regular files in this directory and below.
    /// Anything else, for example a directory or a link, cannot be created, and nothing can be moved
    /// into another directory.
    pub fn allow_replace(&mut self, directory: &File) -> io::Result<()> {
        self.allow(
            directory,
            READ_FILE | WRITE_FILE | CREATE_FILE | REMOVE_FILE,
        )
    }

    /// Also allows to list the names in this directory and below.
    pub fn allow_list(&mut self, directory: &File) -> io::Result<()> {
        self.allow(directory, LIST)
    }

    fn allow(&mut self, directory: &File, allowed: u64) -> io::Result<()> {
        /// `LANDLOCK_RULE_PATH_BENEATH`.
        const PATH_BENEATH: libc::c_int = 1;
        /// `struct landlock_path_beneath_attr`.
        #[repr(C, packed)]
        struct Attributes {
            allowed: u64,
            directory: i32,
        }
        let attributes = Attributes {
            allowed,
            directory: directory.as_raw_fd(),
        };
        // SAFETY: the kernel only reads the structure that belongs to this kind of rule.
        check(unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                self.0.as_raw_fd(),
                PATH_BENEATH,
                &attributes,
                0,
            )
        })
    }

    /// Restricts this thread and those that it creates. This cannot be undone.
    pub fn apply(&self) -> io::Result<()> {
        // SAFETY: the call has no memory operand.
        check(unsafe { libc::syscall(libc::SYS_landlock_restrict_self, self.0.as_raw_fd(), 0) })
    }
}
