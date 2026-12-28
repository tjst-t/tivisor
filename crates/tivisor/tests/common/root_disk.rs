//! Disks with the root file system of a guest.

use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use super::boot::elf;
use super::directory::Directory;

/// Creates a disk with a file system that contains only this program and `/dev`.
pub fn create(files: &Directory, init: &[u8], disk: &Path, options: &[&str], size: &str) {
    let content = files.0.join("content");
    fs::create_dir_all(content.join("dev")).unwrap();
    let program = content.join("init");
    fs::write(&program, elf(init)).unwrap();
    fs::set_permissions(program, fs::Permissions::from_mode(0o755)).unwrap();
    // Not every user has the second directory in the path.
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut path = path.into_encoded_bytes();
    path.extend(b":/usr/sbin:/sbin");
    let result = Command::new("mke2fs")
        .env("PATH", OsString::from_vec(path))
        .args(["-q", "-t", "ext4"])
        .args(options)
        .arg("-d")
        .args([&content, disk])
        .arg(size)
        .output()
        .unwrap_or_else(|e| panic!("cannot run mke2fs, of the package e2fsprogs: {e}"));
    let errors = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{errors}");
}
