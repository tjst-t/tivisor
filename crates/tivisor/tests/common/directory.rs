//! New directories for tests.

#![allow(dead_code, reason = "no test file uses everything")]

use std::ffi::{CString, OsString};
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

/// A new directory that is deleted at the end.
pub struct Directory(pub PathBuf);

impl Directory {
    pub fn new_in(parent: &Path) -> Self {
        let template = parent.join("tivisor-test.XXXXXX");
        let template = CString::new(template.into_os_string().into_vec()).unwrap();
        let template = template.into_raw();
        // SAFETY: the string is writable and belongs to this function.
        let (failed, path) = unsafe {
            let failed = libc::mkdtemp(template).is_null();
            (failed, CString::from_raw(template))
        };
        assert!(!failed, "{}", io::Error::last_os_error());
        Self(OsString::from_vec(path.into_bytes()).into())
    }

    /// With a short path, because the one of a socket can only have 107 bytes. Those of the
    /// directory for temporary files and of this repository can be longer.
    pub fn for_sockets() -> Self {
        Self::new_in(Path::new("/tmp"))
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
