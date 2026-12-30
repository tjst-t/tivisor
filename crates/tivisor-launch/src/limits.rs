//! Whether the control group of this process has limits (chapter 4 of the specification).
//!
//! The VMM stays in it. Without limits, one VM could use up the host.

use std::fs;
use std::io;
use std::mem::MaybeUninit;
use std::path::{Component, Path, PathBuf};

use crate::{check as checked, tell, warn};

const MOUNT: &str = "/sys/fs/cgroup";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Resource {
    Memory,
    Tasks,
    Cpu,
}

impl Resource {
    pub(crate) const ALL: [Self; 3] = [Self::Memory, Self::Tasks, Self::Cpu];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Tasks => "tasks",
            Self::Cpu => "cpu",
        }
    }

    pub(crate) fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|resource| resource.name() == name)
    }

    fn file(self) -> &'static str {
        match self {
            Self::Memory => "memory.max",
            Self::Tasks => "pids.max",
            Self::Cpu => "cpu.max",
        }
    }
}

/// Why a limit does not have to be found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exception {
    /// None is needed.
    NoLimit,
    /// There is one that this process cannot see.
    SetOutside,
}

/// In the order of [`Resource::ALL`].
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Exceptions([Option<Exception>; 3]);

impl Exceptions {
    /// Returns false if there is one already.
    pub(crate) fn set(&mut self, resource: Resource, exception: Exception) -> bool {
        self.0[resource as usize].replace(exception).is_none()
    }

    fn get(&self, resource: Resource) -> Option<Exception> {
        self.0[resource as usize]
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Found {
    Limit {
        value: String,
        file: PathBuf,
    },
    /// This process sees everything up to the real root, and there is no limit.
    None,
    /// The reason.
    Unknown(String),
}

/// Where this process is.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Group {
    /// The own one first, then those around it up to the first one that this process can see.
    directories: Vec<PathBuf>,
}

impl Group {
    /// `memberships` is the content of `/proc/self/cgroup`. The error is the reason why nothing is known.
    pub(crate) fn find(
        memberships: &str,
        mount: &Path,
        is_version_2: bool,
        process: u32,
    ) -> Result<Self, String> {
        let mut lines = memberships.lines();
        let own = match (
            lines.next().and_then(|line| line.strip_prefix("0::/")),
            lines.next(),
        ) {
            (Some(own), None) if is_version_2 => Path::new(own),
            _ => {
                return Err(format!(
                    "the host does not use only version 2 of control groups at {mount:?}"
                ));
            }
        };
        if !own.components().all(|c| matches!(c, Component::Normal(_))) {
            return Err(format!(
                "this process is outside of the control groups that it can see ({own:?})"
            ));
        }
        let own = mount.join(own);
        let directories = own.ancestors().take_while(|path| path.starts_with(mount));
        let directories = directories.map(Path::to_owned).collect();
        // The mount can show another part of the hierarchy than the one that the path begins with.
        let list = own.join("cgroup.procs");
        let members =
            fs::read_to_string(&list).map_err(|e| format!("cannot read {list:?}: {e}"))?;
        if !members.lines().any(|line| line.parse() == Ok(process)) {
            return Err(format!("this process is not in {list:?}"));
        }
        Ok(Self { directories })
    }

    /// The nearest limit.
    pub(crate) fn limit(&self, resource: Resource) -> Found {
        let mut unknown = None;
        for directory in &self.directories {
            let file = directory.join(resource.file());
            let text = match fs::read_to_string(&file) {
                Ok(text) => text,
                // The root has no such files, and others only if somebody has asked for them.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    unknown.get_or_insert(format!("cannot read {file:?}: {e}"));
                    continue;
                }
            };
            // The one for the CPU has two values, and the second one is only a time.
            match text.split_whitespace().next() {
                Some("max") => {}
                Some(value) if value.bytes().all(|b| b.is_ascii_digit()) => {
                    return Found::Limit {
                        value: text.trim_end().into(),
                        file,
                    };
                }
                _ => {
                    unknown.get_or_insert(format!("{file:?} has an unknown value"));
                }
            }
        }
        if let Some(reason) = unknown {
            return Found::Unknown(reason);
        }
        // Every group has this file, except for the real root.
        let Some(top) = self.directories.last() else {
            return Found::Unknown("there is no control group".into());
        };
        match top.join("cgroup.events").try_exists() {
            Ok(false) => Found::None,
            Ok(true) => Found::Unknown(format!(
                "{top:?} is not the root of all control groups, and this process cannot see those \
                 around it"
            )),
            Err(e) => Found::Unknown(format!("cannot find out whether {top:?} is the root: {e}")),
        }
    }

    /// Whether the memory of the VM can get to the swap space of the host.
    pub(crate) fn can_swap(&self) -> bool {
        let mut directories = self.directories.iter();
        !directories.any(|directory| {
            let value = fs::read_to_string(directory.join("memory.swap.max"));
            value.is_ok_and(|value| value.trim_end() == "0")
        })
    }
}

/// What to do about the result: go on with a message, or a reason to refuse the start.
pub(crate) fn judge(
    resource: Resource,
    found: &Found,
    exception: Option<Exception>,
) -> Result<String, String> {
    let name = resource.name();
    match (found, exception) {
        (Found::Limit { value, file }, _) => {
            Ok(format!("the limit for {name} is {value:?} in {file:?}"))
        }
        (_, Some(Exception::NoLimit)) => Ok(format!(
            "warning: there may be no limit for {name}, so this VM can use up what the host has"
        )),
        (Found::Unknown(_), Some(Exception::SetOutside)) => Ok(format!(
            "warning: the limit for {name} is not visible here, and nobody has checked it"
        )),
        (Found::None, Some(Exception::SetOutside)) => Err(format!(
            "there is no limit for {name}, also not outside: this process can see all control groups \
             around it. Set one, or use --no-limit {name} instead of --limit-set-outside {name}"
        )),
        (Found::None, None) => Err(format!(
            "there is no limit for {name}, so this VM could use up what the host has. Set one, or use \
             --no-limit {name}"
        )),
        (Found::Unknown(reason), None) => Err(format!(
            "it is not known whether there is a limit for {name}: {reason}. If somebody has set one \
             outside, use --limit-set-outside {name}"
        )),
    }
}

pub(crate) fn is_version_2(mount: &str) -> bool {
    let Ok(path) = std::ffi::CString::new(mount) else {
        return false;
    };
    let mut status = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the path ends with a zero, and the kernel fills the structure, which has its size.
    let result = checked(unsafe { libc::statfs(path.as_ptr(), status.as_mut_ptr()) });
    // SAFETY: the call has filled it.
    result.is_ok() && unsafe { status.assume_init() }.f_type == libc::CGROUP2_SUPER_MAGIC
}

/// Refuses the start of a VM without limits. The error is a message for the user.
pub(crate) fn check(exceptions: &Exceptions) -> Result<(), String> {
    let group = fs::read_to_string("/proc/self/cgroup")
        .map_err(|e| format!("cannot read /proc/self/cgroup: {e}"))
        .and_then(|memberships| {
            let is_version_2 = is_version_2(MOUNT);
            Group::find(
                &memberships,
                Path::new(MOUNT),
                is_version_2,
                std::process::id(),
            )
        });
    let mut problems = Vec::new();
    for resource in Resource::ALL {
        let found = match &group {
            Ok(group) => group.limit(resource),
            Err(reason) => Found::Unknown(reason.clone()),
        };
        match judge(resource, &found, exceptions.get(resource)) {
            Ok(message) => tell("", message),
            Err(problem) => problems.push(problem),
        }
    }
    if !problems.is_empty() {
        return Err(problems.join("\ntivisor-launch: error: "));
    }
    if group.is_ok_and(|group| group.can_swap()) {
        warn(
            "memory.swap.max is not 0, so the memory of the guest can get to the disks of the host",
        );
    }
    Ok(())
}
