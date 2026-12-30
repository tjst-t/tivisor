//! Opens taps and block devices for the VMM (3.2).

use std::fmt::Display;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

use tivisor_common::open_file::{identity, status};

use crate::arguments::{Device, Source, Value};
use crate::paths::{Node, parts};
use crate::users::{Vmm, with_effective};
use crate::{check, warn};

/// A device that the VMM gets.
pub(crate) struct Opened {
    pub(crate) file: OwnedFd,
    pub(crate) value: Value,
}

impl Device {
    /// The error is a message for the user.
    pub(crate) fn open(&self, vmm: &Vmm) -> Result<Opened, String> {
        let (file, mtu) = match &self.source {
            Source::Tap(name) => open_tap(name, vmm)?,
            Source::Block { path, read_only } => (open_block(path, *read_only)?, 0),
        };
        let descriptor = file.as_raw_fd();
        Ok(Opened {
            file,
            value: Value { descriptor, mtu },
        })
    }
}

/// Opens an existing tap as the user of the VMM, who owns it, and finds its MTU.
fn open_tap(name: &str, vmm: &Vmm) -> Result<(OwnedFd, u32), String> {
    let failed = |e: &dyn Display| format!("cannot use the tap {name:?}: {e}");
    // SAFETY: all bytes of this structure can be zero.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    // The arguments were checked, so there is a zero at the end.
    for (to, from) in request.ifr_name.iter_mut().zip(name.bytes()) {
        *to = from as libc::c_char;
    }
    // It has to exist, because a privileged user would create it below. The VMM cannot ask for the MTU
    // from its own network namespace.
    let kind = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC;
    // SAFETY: the call has no memory operand.
    let socket = check(unsafe { libc::socket(libc::AF_UNIX, kind, 0) }).map_err(|e| failed(&e))?;
    // SAFETY: it was just created and has no other owner.
    let socket = unsafe { OwnedFd::from_raw_fd(socket as libc::c_int) };
    // SAFETY: the kernel uses only the structure.
    check(unsafe { libc::ioctl(socket.as_raw_fd(), libc::SIOCGIFMTU, &raw mut request) })
        .map_err(|e| failed(&e))?;
    // SAFETY: the kernel has set this field.
    let mtu = unsafe { request.ifr_ifru.ifru_mtu } as u32;

    let flags = libc::O_RDWR | libc::O_CLOEXEC;
    // SAFETY: the path ends with a zero.
    let tap = check(unsafe { libc::open(c"/dev/net/tun".as_ptr(), flags) })
        .map_err(|e| failed(&format!("/dev/net/tun: {e}")))?;
    // SAFETY: it was just created and has no other owner.
    let tap = unsafe { OwnedFd::from_raw_fd(tap as libc::c_int) };
    let kind = libc::IFF_TAP | libc::IFF_NO_PI | libc::IFF_VNET_HDR;
    request.ifr_ifru.ifru_flags = kind as libc::c_short;
    let mut choose = || {
        // SAFETY: the kernel uses only the structure.
        let result =
            check(unsafe { libc::ioctl(tap.as_raw_fd(), libc::TUNSETIFF, &raw mut request) });
        result.map_err(|e| match e.raw_os_error() {
            Some(libc::EPERM) => failed(&format!("{e}. It must belong to the user of the VMM")),
            Some(libc::EBUSY) => failed(&format!("{e}. Another program uses it, probably a VM")),
            Some(libc::EINVAL) => failed(&format!("{e}. It has to be a tap with one queue")),
            _ => failed(&e),
        })
    };
    match vmm {
        Vmm::Same => choose()?,
        Vmm::Separate { user, .. } => with_effective(*user, choose)?,
    };
    Ok((tap, mtu))
}

/// Refuses names that the content of a disk can decide: a guest could write something to its own disk
/// that makes such a name lead to it, and root would open that disk for another VM. Returns a warning for
/// names that can change in other ways. The error is a message for the user.
pub(crate) fn check_name(path: &Path) -> Result<Option<&'static str>, String> {
    const OTHERS: &str = "Use a name in /dev/disk/by-id or /dev/disk/by-path, or the name of a logical \
                          volume (/dev/VG/LV or /dev/mapper/NAME)";
    let parts = parts(path)?;
    let parts: Vec<_> = parts.iter().map(|part| part.to_string_lossy()).collect();
    let parts: Vec<&str> = parts.iter().map(|part| part.as_ref()).collect();
    let is_from_content = match parts[..] {
        ["dev", "disk", "by-id", name] => ["lvm-pv-uuid-", "md-uuid-", "md-name-"]
            .iter()
            .any(|start| name.starts_with(start)),
        ["dev", "disk", "by-path", _] => false,
        // For example by-uuid and by-label. This does not know what others are.
        ["dev", "disk", ..] => true,
        ["dev", "md", ..] => true,
        ["dev", _, ..] => false,
        _ => return Err(format!("this is not in /dev. {OTHERS}")),
    };
    if is_from_content {
        return Err(format!(
            "the content of a disk decides which one has this name, so a guest could make it lead to \
             another disk. {OTHERS}"
        ));
    }
    let can_change = matches!(parts[..], ["dev", _] | ["dev", "block", _]);
    Ok(can_change.then_some(
        "this name can mean another disk after a restart of the host. Better use one in \
         /dev/disk/by-id",
    ))
}

fn open_block(path: &Path, read_only: bool) -> Result<OwnedFd, String> {
    let failed = |e: &dyn Display| format!("cannot use the block device {path:?}: {e}");
    if let Some(warning) = check_name(path).map_err(|e| failed(&e))? {
        warn(format_args!("{path:?}: {warning}"));
    }
    let node = Node::find(path).map_err(|e| failed(&e))?;
    let is_block = |status: &libc::stat| status.st_mode & libc::S_IFMT == libc::S_IFBLK;
    if !is_block(&node.status) {
        return Err(failed(&format!("{:?} is not a block device", node.path)));
    }
    let access = match read_only {
        true => libc::O_RDONLY,
        false => libc::O_RDWR,
    };
    // Two VMs cannot both have it like this, nor a VM and a mount.
    let file = node.open(access | libc::O_EXCL).map_err(|e| {
        failed(&match e.raw_os_error() {
            Some(libc::EBUSY) => {
                format!("{e}. The host uses it, or another VM, or it is given twice")
            }
            _ => e.to_string(),
        })
    })?;
    let opened: io::Result<libc::stat> = status(&file);
    let opened = opened.map_err(|e| failed(&e))?;
    let numbers = |status: &libc::stat| (identity(status), status.st_rdev);
    if !is_block(&opened) || numbers(&opened) != numbers(&node.status) {
        return Err(failed(
            &"another file was opened than the one that was checked",
        ));
    }
    Ok(file)
}
