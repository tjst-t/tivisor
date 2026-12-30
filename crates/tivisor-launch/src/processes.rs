//! Whether a process of the user of the VMM is left (9.1).
//!
//! It could stop the test as this user, or trace the new VMM as soon as that is no longer root. This
//! check only finds what exists now, and what `/proc` shows: nothing outside of the own PID namespace.

use std::fs;
use std::io;

use crate::users::Vmm;

/// Root needs CAP_SYS_PTRACE to see everything with `hidepid`, and it is not one of those that this
/// program needs. So this never relies on it. The error is the reason why nothing is known.
pub(crate) fn check_mount(mounts: &str) -> Result<(), String> {
    // The last one is what is visible.
    let mount = mounts.lines().rev().find_map(|line| {
        let (mount, system) = line.split_once(" - ")?;
        let mount: Vec<_> = mount.split(' ').collect();
        (mount.get(4) == Some(&"/proc")).then_some((*mount.get(3)?, system))
    });
    let Some((root, system)) = mount else {
        return Err("nothing is mounted at /proc".into());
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

/// Whether a process with this file `status` can do something as the user. A process that has ended, and
/// that only waits for its parent, cannot. But its first thread can end before the others.
pub(crate) fn can_act(status: &str, user: u32) -> Option<bool> {
    let field = |name: &str| {
        let mut lines = status.lines();
        lines.find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
    };
    // The real, effective and saved one, and that for files.
    let users = field("Uid")?.split_whitespace().map(|uid| uid.parse());
    let users = users.collect::<Result<Vec<u32>, _>>().ok()?;
    let state = field("State")?.trim_start().chars().next()?;
    let threads: u32 = field("Threads")?.trim().parse().ok()?;
    let has_ended = matches!(state, 'Z' | 'X') && threads <= 1;
    (users.len() == 4).then_some(users.contains(&user) && !has_ended)
}

/// The error is the reason why the result is not known.
fn find(user: u32) -> Result<Vec<u32>, String> {
    let read =
        |path: &str| fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"));
    check_mount(&read("/proc/self/mountinfo")?)?;
    let failed = |e: io::Error| format!("cannot read /proc: {e}");
    let mut found = Vec::new();
    let mut is_own_there = false;
    for entry in fs::read_dir("/proc").map_err(failed)? {
        let name = entry.map_err(failed)?.file_name();
        let Some(process) = name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        let path = format!("/proc/{process}/status");
        let status = match fs::read(&path) {
            Ok(status) => status,
            // It has ended since then.
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => continue,
            Err(e) => return Err(format!("cannot read {path}: {e}")),
        };
        // Its name can have any bytes.
        let status = String::from_utf8_lossy(&status);
        if can_act(&status, user).ok_or_else(|| format!("{path} has an unknown form"))? {
            found.push(process);
        }
        is_own_there |= process == std::process::id();
    }
    match is_own_there {
        true => Ok(found),
        false => Err("/proc shows the processes of another PID namespace".into()),
    }
}

/// Refuses the start if a process of the user is left. The error is a message for the user, and only
/// has the numbers of the processes, because whoever controls them can choose their names.
pub(crate) fn check(vmm: &Vmm) -> Result<(), String> {
    let Vmm::Separate { user, .. } = vmm else {
        return Ok(());
    };
    let uid = user.uid;
    let found = find(uid).map_err(|reason| {
        format!(
            "it is not known whether a process of the user of the VMM ({uid}) is left: {reason}"
        )
    })?;
    if found.is_empty() {
        return Ok(());
    }
    let found: Vec<_> = found.iter().map(u32::to_string).collect();
    Err(format!(
        "there are processes of the user of the VMM ({uid}): {}. They could take over the new VMM, and \
         the last VM may still run. Every VM needs a user of its own, and all of its processes have to \
         end first",
        found.join(", ")
    ))
}
