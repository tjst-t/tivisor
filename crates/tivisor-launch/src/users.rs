//! Who the VMM is, and who operates the VM (3.4 and 8.2 of the specification).

use std::fs;

use crate::arguments::UserNames;
use crate::{check, warn};

/// Every system has this one for users that it does not know, unless the administrator has chosen
/// another one.
const UNKNOWN: u32 = 65534;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct User {
    pub(crate) uid: u32,
    /// The primary group.
    pub(crate) gid: u32,
}

/// What the VMM becomes.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Vmm {
    /// Without root, this process cannot become somebody else.
    Same,
    Separate {
        user: User,
        /// All supplementary groups.
        groups: Vec<u32>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Users {
    pub(crate) vmm: Vmm,
    pub(crate) operator: Option<User>,
}

/// The files with the names of this host. Only root can change them.
pub(crate) struct Names {
    pub(crate) users: Result<String, String>,
    pub(crate) groups: Result<String, String>,
    /// The numbers for users and groups that the kernel cannot name.
    pub(crate) unknown: [u32; 2],
}

impl Names {
    fn of_host() -> Result<Self, String> {
        let read = |path: &str| {
            let content = fs::read(path).map_err(|e| format!("cannot read {path}: {e}"))?;
            Ok(String::from_utf8_lossy(&content).into_owned())
        };
        let number = |name: &str| {
            let path = format!("/proc/sys/kernel/{name}");
            let text = read(&path)?;
            let number = text.trim().parse::<u32>();
            number.map_err(|_| format!("{path} has no number"))
        };
        Ok(Self {
            users: read("/etc/passwd"),
            groups: read("/etc/group"),
            unknown: [number("overflowuid")?, number("overflowgid")?],
        })
    }

    /// The fields of the lines of a file.
    fn lines(file: &Result<String, String>) -> impl Iterator<Item = Vec<&str>> {
        let text = file.as_deref().unwrap_or_default();
        text.lines().map(|line| line.split(':').collect())
    }

    /// The user with this name, or `UID:GID`.
    fn user(&self, argument: &str, text: &str) -> Result<User, String> {
        let wrong = |problem: &str| format!("{argument} {text:?}: {problem}");
        let (uid, gid) = match text.split_once(':') {
            Some((uid, gid)) => (number(uid), number(gid)),
            None => {
                self.users.as_ref().map_err(|e| wrong(e))?;
                let user = Self::lines(&self.users).find(|line| line[0] == text);
                let user = user.ok_or_else(|| {
                    wrong(
                        "there is no such user in /etc/passwd. For a user from somewhere else, write \
                         UID:GID",
                    )
                })?;
                let field = |at: usize| user.get(at).and_then(|text| number(text));
                (field(2), field(3))
            }
        };
        let (Some(uid), Some(gid)) = (uid, gid) else {
            return Err(wrong("the numbers of the user and the group are wrong"));
        };
        let user = User { uid, gid };
        if uid == 0 || gid == 0 {
            return Err(wrong("the user or the primary group is root"));
        }
        if [UNKNOWN, u32::MAX, self.unknown[0]].contains(&uid) || self.is_unknown_group(gid) {
            return Err(wrong(
                "the number of the user or the primary group can stand for anybody",
            ));
        }
        Ok(user)
    }

    fn group(&self, text: &str) -> Result<u32, String> {
        let wrong = |problem: &str| format!("--vmm-group {text:?}: {problem}");
        let gid = match number(text) {
            Some(gid) => gid,
            None => {
                self.groups.as_ref().map_err(|e| wrong(e))?;
                let group = Self::lines(&self.groups).find(|line| line[0] == text);
                let gid = group.and_then(|group| number(group.get(2)?));
                gid.ok_or_else(|| wrong("there is no such group in /etc/group"))?
            }
        };
        if gid == 0 || self.is_unknown_group(gid) {
            return Err(wrong("this group is root, or can stand for anybody"));
        }
        Ok(gid)
    }

    fn is_unknown_group(&self, gid: u32) -> bool {
        [UNKNOWN, u32::MAX, self.unknown[1]].contains(&gid)
    }

    /// Whether `/etc/group` adds the user to the group.
    fn is_member(&self, user: User, group: u32) -> bool {
        let field = |line: &[&str], at: usize| line.get(at).and_then(|text| number(text));
        let names = Self::lines(&self.users);
        let names = names.filter(|line| field(line, 2) == Some(user.uid));
        let names: Vec<_> = names.map(|line| line[0]).collect();
        let mut groups = Self::lines(&self.groups).filter(|line| field(line, 2) == Some(group));
        groups.any(|line| {
            let members = line.get(3).copied().unwrap_or_default();
            members.split(',').any(|member| names.contains(&member))
        })
    }

    /// The users for these names, and a warning. The error is a message for the user.
    pub(crate) fn find(&self, names: &UserNames) -> Result<(Users, Option<String>), String> {
        let UserNames::Separate {
            vmm,
            vmm_group,
            operator,
        } = names
        else {
            let users = Users {
                vmm: Vmm::Same,
                operator: None,
            };
            return Ok((users, None));
        };
        let user = self.user("--vmm-user", vmm)?;
        let groups = vmm_group.iter().map(|group| self.group(group));
        let groups = groups.collect::<Result<Vec<_>, _>>()?;
        let operator = operator.as_deref();
        let operator = operator
            .map(|operator| self.user("--operator-user", operator))
            .transpose()?;
        let mut warning = None;
        if let Some(operator) = operator {
            if operator.uid == user.uid {
                return Err(
                    "--vmm-user and --operator-user are the same user. Whoever takes the VMM over \
                     could use the commands of the operator"
                        .into(),
                );
            }
            // The VMM could connect to its own socket, and use what the operator saves.
            if operator.gid == user.gid || groups.contains(&operator.gid) {
                return Err(
                    "the primary group of --operator-user is also a group of the VMM. Give the \
                     operator a group of its own"
                        .into(),
                );
            }
            // Not for `--vmm-group`, which many users can share, such as that of /dev/kvm.
            if self.is_member(operator, user.gid) {
                warning = Some(format!(
                    "the operator (user {}) is in the primary group of the VMM (group {}), so both can \
                     use files that belong to this group",
                    operator.uid, user.gid
                ));
            }
        }
        let vmm = Vmm::Separate { user, groups };
        Ok((Users { vmm, operator }, warning))
    }
}

/// Only digits.
fn number(text: &str) -> Option<u32> {
    let is_number = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    text.parse().ok().filter(|_| is_number)
}

pub(crate) fn is_root() -> bool {
    // SAFETY: the call has no operands.
    unsafe { libc::geteuid() == 0 }
}

/// Refuses combinations that this process cannot do. The error is a message for the user.
fn check_own_user(names: &UserNames, is_root: bool, share_network: bool) -> Result<(), String> {
    let is_same = *names == UserNames::Same;
    match (names, is_root) {
        (UserNames::Same, true) => Err(
            "--same-user cannot be used as root, because the VMM would be root. Use --vmm-user"
                .into(),
        ),
        (_, false) if !(is_same && share_network) => Err(
            "only root can give the VMM a user and a network of its own. Without root, --same-user and \
             --share-network are necessary, which separate less"
                .into(),
        ),
        _ => Ok(()),
    }
}

/// Finds the users that the arguments name. The error is a message for the user.
pub(crate) fn find(names: &UserNames, share_network: bool) -> Result<Users, String> {
    // Whoever starts a program with the setuid bit chooses its arguments, and they are trusted here.
    // SAFETY: the call has no memory operand.
    if unsafe { libc::getauxval(libc::AT_SECURE) } != 0 {
        return Err("this program must not have the setuid bit or file capabilities".into());
    }
    check_own_user(names, is_root(), share_network)?;
    let (users, warning) = match names {
        UserNames::Same => {
            warn(
                "the VMM has the same user as whoever has started it (--same-user). Whoever takes it \
                 over can do everything that this user can do, unless its other restrictions stop that",
            );
            let users = Users {
                vmm: Vmm::Same,
                operator: None,
            };
            (users, None)
        }
        UserNames::Separate { .. } => Names::of_host()?.find(names)?,
    };
    if let Some(warning) = warning {
        warn(warning);
    }
    Ok(users)
}

/// Asks the kernel, because a wrong answer here would decide what this process can open.
fn check_effective(expected: User) -> Result<(), String> {
    // SAFETY: the calls have no operands.
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    match (User { uid, gid }) == expected {
        true => Ok(()),
        false => Err(format!(
            "cannot use another user for a moment (CAP_SETUID, CAP_SETGID): this process has the user \
             {uid} and the group {gid} instead of {} and {}",
            expected.uid, expected.gid
        )),
    }
}

/// Does something with another effective user and group, as only root can. After an error, this process
/// may have any of them, and has to end. Its real user is always root.
pub(crate) fn with_effective<T>(
    user: User,
    action: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    // SAFETY: the calls have no operands.
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    // SAFETY: the calls have no memory operand.
    let set_group = |gid| check(unsafe { libc::setegid(gid) });
    // SAFETY: as above.
    let set_user = |uid| check(unsafe { libc::seteuid(uid) });
    let failed = |e| format!("cannot use another user for a moment (CAP_SETUID, CAP_SETGID): {e}");
    // Only root can change the group, so the user is the last one here and the first one later.
    set_group(user.gid)
        .and_then(|_| set_user(user.uid))
        .map_err(failed)?;
    check_effective(user)?;
    let result = action();
    set_user(uid).and_then(|_| set_group(gid)).map_err(failed)?;
    check_effective(User { uid, gid })?;
    result
}
