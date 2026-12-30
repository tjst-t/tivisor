//! Whether a process of the user of the VMM, or of `tivisor-variables`, is left (3.1.2).
//!
//! It could trace the new one as soon as that is no longer root. Two different ways have to find none:
//! `/proc` shows the numbers of the processes, but misses one that ends while its child begins, and a
//! single thread with another user. A child can let the kernel count, which misses neither, but this has
//! no numbers. Both only find what exists now, `/proc` in the own PID namespace and those inside of it,
//! and the kernel in the own user namespace.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use crate::users::{Identity, Program};
use crate::{Failure, check as check_call, child};

/// How long a process can be left, such as that of a VM that is just ending. `tivisor-variables` ends a
/// bit after its VMM, and first completes what it writes.
fn limit(program: Program) -> Duration {
    Duration::from_secs(match program {
        Program::Vmm => 1,
        Program::Variables => 5,
    })
}

/// `/proc` can hide processes with `hidepid`. The kernel shows them to root nevertheless only with
/// CAP_SYS_PTRACE, which this program does not ask for. So it never relies on that. `id` is the number of
/// the mount. The error is the reason why nothing is known.
pub(crate) fn check_mount(mounts: &str, id: u64) -> Result<(), String> {
    // There can be several at one place.
    let mount = mounts.lines().find_map(|line| {
        let (mount, system) = line.split_once(" - ")?;
        let mount: Vec<_> = mount.split(' ').collect();
        (mount[0].parse() == Ok(id)).then_some((*mount.get(3)?, system))
    });
    let Some((root, system)) = mount else {
        return Err("the mount of /proc is not known".into());
    };
    let system: Vec<_> = system.split(' ').collect();
    if root != "/" || system[0] != "proc" {
        return Err("/proc is not a complete file system of this kind".into());
    }
    let mut options = system.last().unwrap_or(&"").split(',');
    match options.find(|option| option.starts_with("hidepid=")) {
        None | Some("hidepid=0" | "hidepid=off") => Ok(()),
        Some(option) => Err(format!(
            "/proc is mounted with {option}, which can hide processes. For a service of systemd, do not \
             use ProtectProc="
        )),
    }
}

/// A field of a file `status`.
fn field<'a>(status: &'a str, name: &str) -> Option<&'a str> {
    let mut lines = status.lines();
    lines.find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
}

/// Whether `/proc` belongs to the PID namespace of this process, whose file `status` this is. For another
/// one, the kernel shows a number for each namespace on the way.
pub(crate) fn is_own_namespace(status: &str) -> bool {
    let own = std::process::id().to_string();
    field(status, "NSpid").is_some_and(|numbers| numbers.split_whitespace().eq([&own]))
}

/// Whether a process with this file `status` can do something as the user. A process that has ended, and
/// that only waits for its parent, cannot. But its first thread can end before the others.
pub(crate) fn can_act(status: &str, user: u32) -> Option<bool> {
    let field = |name| field(status, name);
    // The real, effective and saved one, and that for files.
    let users = field("Uid")?.split_whitespace().map(|uid| uid.parse());
    let users = users.collect::<Result<Vec<u32>, _>>().ok()?;
    let state = field("State")?.trim_start().chars().next()?;
    let threads: u32 = field("Threads")?.trim().parse().ok()?;
    let has_ended = matches!(state, 'Z' | 'X') && threads <= 1;
    (users.len() == 4).then_some(users.contains(&user) && !has_ended)
}

/// The number of the mount that this file is in.
fn mount_of(file: &File) -> io::Result<u64> {
    // SAFETY: all bytes of this structure can be zero.
    let mut status: libc::statx = unsafe { std::mem::zeroed() };
    let (flags, mask) = (libc::AT_EMPTY_PATH, libc::STATX_MNT_ID);
    // SAFETY: the path ends with a zero, and the kernel only writes to the structure.
    let result =
        unsafe { libc::statx(file.as_raw_fd(), c"".as_ptr(), flags, mask, &raw mut status) };
    check_call(result)?;
    match status.stx_mask & mask {
        0 => Err(io::ErrorKind::Unsupported.into()),
        _ => Ok(status.stx_mnt_id),
    }
}

/// The error is the reason why the result is not known.
fn find(user: u32) -> Result<Vec<u32>, String> {
    let failed = |e: io::Error| format!("cannot read /proc: {e}");
    // Everything goes through this descriptor, so it is all from the mount that is checked.
    let directory = File::open("/proc").map_err(failed)?;
    let path = |name: &str| format!("/proc/self/fd/{}/{name}", directory.as_raw_fd());
    let read = |name: &str| fs::read_to_string(path(name));
    let mounts = read("self/mountinfo").map_err(failed)?;
    check_mount(&mounts, mount_of(&directory).map_err(failed)?)?;
    if !is_own_namespace(&read("self/status").map_err(failed)?) {
        return Err("/proc shows the processes of another PID namespace".into());
    }
    let mut found = Vec::new();
    for entry in fs::read_dir(path("")).map_err(failed)? {
        let name = entry.map_err(failed)?.file_name();
        let Some(process) = name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        let status = match fs::read(path(&format!("{process}/status"))) {
            Ok(status) => status,
            // It has ended since then.
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => continue,
            Err(e) => return Err(format!("cannot read /proc/{process}/status: {e}")),
        };
        // Its name can have any bytes.
        let status = String::from_utf8_lossy(&status);
        let unknown = || format!("/proc/{process}/status has an unknown form");
        if can_act(&status, user).ok_or_else(unknown)? {
            found.push(process);
        }
    }
    Ok(found)
}

/// Whether other processes of the same user could change what a child says. After a change of the user,
/// the kernel gives this value to the process, and only with 1 they can trace it. The child looks at its
/// own value too, but could not be believed then.
fn check_protection() -> Result<(), String> {
    let path = "/proc/sys/fs/suid_dumpable";
    let value = fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    match value.trim() {
        "0" | "2" => Ok(()),
        value => Err(format!(
            "{path} is {value}, so other users can trace processes that were root. It must be 0 or 2"
        )),
    }
}

/// Refuses the start if a process of the user is left, or if the user cannot run the file. The error is a
/// message for the user, and only has the numbers of the processes, because whoever controls them can
/// choose their names.
pub(crate) fn check(program: Program, identity: &Identity, file: &OsStr) -> Result<(), Failure> {
    let Identity::Separate { user, .. } = identity else {
        // There is always one: whoever has started this program.
        return child::try_start(program, identity, file).map(|_| ());
    };
    let uid = user.uid;
    let who = format!("the user of {program} ({uid})");
    let what = match program {
        Program::Vmm => "the new VMM",
        Program::Variables => "the new process with the UEFI variables",
    };
    let advice = format!(
        "They could take over {what}, and the last VM may still run. Every VM needs users of its own, and all \
         of its processes have to end first. A process in a container can have the same number as user too"
    );
    check_protection()?;
    let start = Instant::now();
    loop {
        let found = find(uid).map_err(|reason| {
            format!("it is not known whether a process of {who} is left: {reason}")
        })?;
        if found.is_empty() && child::try_start(program, identity, file)? {
            return Ok(());
        }
        if start.elapsed() >= limit(program) {
            if !found.is_empty() {
                let found: Vec<_> = found.iter().map(u32::to_string).collect();
                let found = found.join(", ");
                return Err(format!("there are processes of {who}: {found}. {advice}").into());
            }
            return Err(format!(
                "there are processes of {who}, but /proc does not show them. {advice}. One that has \
                 ended also counts until its parent has waited for it. This message also appears if the \
                 control group allows too few tasks"
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
