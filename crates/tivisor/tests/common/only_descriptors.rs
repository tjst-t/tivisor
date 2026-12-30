//! Lets a program open nothing except for what `tivisor` needs in every case (5.3 in
//! `docs/spec/05-isolation/02-design.md`).

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::process::Command;

/// What the process may still open besides the program itself, as the table in the document has it.
/// These are the C library, the KVM of the host, and what the host tells about itself.
const READABLE: [&str; 4] = ["/lib", "/lib64", "/proc", "/sys/module/kvm"];
const KVM: &str = "/dev/kvm";
/// What the process can do without. The tests do not allow it, so they show that it starts then.
const OPTIONAL: [&str; 2] = ["/sys/fs/cgroup", "/sys/kernel/mm/hugepages"];

/// Restricts the process that the command starts. Everything that it inherits stays usable. The host
/// must have Landlock.
pub fn restrict(command: &mut Command) {
    /// The names are those of `linux/landlock.h`, without `LANDLOCK_ACCESS_FS_`.
    const EXECUTE: u64 = 1 << 0;
    const WRITE_FILE: u64 = 1 << 1;
    const READ_FILE: u64 = 1 << 2;
    const IOCTL_DEV: u64 = 1 << 15;
    let files: u64 = (1 << 16) - 1;
    // SAFETY: the kernel only reads the number.
    let rules = unsafe {
        let size = size_of_val(&files);
        libc::syscall(libc::SYS_landlock_create_ruleset, &raw const files, size, 0)
    };
    assert!(rules >= 0, "{}", io::Error::last_os_error());
    // SAFETY: the descriptor was just created and has no other owner.
    let rules = unsafe { OwnedFd::from_raw_fd(rules as libc::c_int) };
    let allow = |path: &std::path::Path, allowed: u64| {
        /// `struct landlock_path_beneath_attr`.
        #[repr(C, packed)]
        struct Attributes {
            allowed: u64,
            directory: i32,
        }
        let mut options = File::options();
        let file = options.read(true).custom_flags(libc::O_PATH).open(path);
        let file = file.unwrap_or_else(|e| panic!("{path:?}: {e}"));
        let attributes = Attributes {
            allowed,
            directory: file.as_raw_fd(),
        };
        // SAFETY: the kernel only reads the structure that belongs to this kind of rule.
        let result = unsafe {
            let add = libc::SYS_landlock_add_rule;
            libc::syscall(add, rules.as_raw_fd(), 1, &raw const attributes, 0)
        };
        assert_eq!(result, 0, "{path:?}: {}", io::Error::last_os_error());
    };
    allow(command.get_program().as_ref(), EXECUTE | READ_FILE);
    for path in READABLE {
        allow(path.as_ref(), EXECUTE | READ_FILE);
    }
    allow(KVM.as_ref(), READ_FILE | WRITE_FILE | IOCTL_DEV);
    // SAFETY: the function only makes two system calls, which are allowed after a fork.
    unsafe {
        command.pre_exec(move || {
            let restrict = libc::SYS_landlock_restrict_self;
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1_u64, 0_u64, 0_u64, 0_u64) != 0
                || libc::syscall(restrict, rules.as_raw_fd(), 0) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        })
    };
}

/// Whoever starts `tivisor` like this uses the table.
#[test]
fn the_document_has_everything_that_the_process_may_open() {
    let document = include_str!("../../../../docs/spec/05-isolation/02-design.md");
    let table = document
        .split("**記述子だけで起動するときに開くもの**")
        .nth(1);
    let table = table.expect("the document has the table").trim_start();
    let rows = table.lines().skip_while(|line| !line.starts_with('|'));
    let rows = rows.skip(2).take_while(|line| line.starts_with('|'));
    let paths: Vec<_> = rows.filter_map(|row| row.split('`').nth(1)).collect();
    let expected = READABLE.into_iter().chain([KVM]).chain(OPTIONAL);
    let expected: Vec<_> = expected.collect();
    assert_eq!(paths, expected);
}
