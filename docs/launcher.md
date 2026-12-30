# Starting the VMM as a user of its own

**This is experimental.** `tivisor-launch` starts `tivisor` with a user, a network namespace and open devices, so that a guest that has taken over `tivisor` can reach less of the host. Its arguments can change in any version. What is missing:

- It is not in the archive of a release, and the examples for systemd do not use it. Build it from the source: `cargo build --release`.
- It cannot start `tivisor-variables`, so a VM with `--variables-with` cannot use it yet.

**Build it as an ordinary user, but do not run it as root from `target/`.** Whoever can write there could replace it. Install a copy that only root can change, and use that:

```sh
sudo install -o root -g root -m 0755 target/release/tivisor target/release/tivisor-launch /usr/local/bin/
```

For most VMs, [the services for systemd](systemd.md) are easier, and need no program that runs as root.

## What it does

It starts as root, prepares what follows, and then becomes `tivisor`. While the VM runs, no process of TiVisor is root.

1. It checks that the memory, the number of tasks and the CPU time of the VM are limited, and that no process of the user of the VMM is left.
2. It creates the socket for the API.
3. It opens the taps and the block devices, and before them the files of a saved VM.
4. It moves into a new network namespace, which has no interfaces.
5. It becomes the user of the VMM, and gives up all privileges.
6. It becomes `tivisor`, with the same process ID.

## Start a VM

Each VM needs two users that nothing else uses: one for the VMM, and one for whoever operates the VM. As root:

```sh
useradd --system --user-group --shell /usr/sbin/nologin tivisor-vm1
useradd --system --user-group --shell /usr/sbin/nologin tiop-vm1
ip tuntap add vm1-tap0 mode tap user tivisor-vm1 vnet_hdr
ip link set vm1-tap0 up
install -d -m 0711 /run/tivisor-vm1
```

Create the tap again before every start, with `ip tuntap del vm1-tap0 mode tap` and the two commands above. A VMM that a guest has taken over can change the settings of its tap, such as its owner, and these stay for the next start.

This starts the VM, in a service with limits. The memory is that of the guest, 1/64 of it, and 256 MiB:

```sh
systemd-run --unit tivisor-vm1 -p MemoryMax=2336M -p MemorySwapMax=0 -p CPUQuota=200% -p TasksMax=1024 \
    /usr/local/bin/tivisor-launch \
    --vmm-user tivisor-vm1 --vmm-group kvm \
    --operator-user tiop-vm1 --api /run/tivisor-vm1/api \
    --tap lan=vm1-tap0 \
    --block data=/dev/vg0/vm1 \
    -- /usr/local/bin/tivisor run --cpus 2 --memory-mib 2048 \
    --firmware /usr/local/share/tivisor/OVMF.fd \
    --disk-with fd=@data \
    --nic-with mac=52:54:00:12:34:56,mtu=@lan,fd=@lan
```

- **The arguments after `--` are those of `tivisor`,** and begin with its absolute path. `tivisor-launch` replaces `fd=@NAME` and `mtu=@NAME` in the values of `--disk-with` and `--nic-with`, and adds `--api-fd` and `--api-user` itself. A value of `--disk-with` with `file=` never changes.
- **`tivisor` opens all other files itself,** such as the firmware, a kernel or a disk that is a file. So the user of the VMM needs the permission for them:
  - **The firmware, the kernel and the initramfs belong to root, and the VMM can only read them.** The same is true for their directories. Otherwise a guest that has taken over the VMM could change what the next start runs.
  - A disk that is a file and that the guest can write to belongs to the user of the VMM, and no other user can write to it. The VMM can only read the others.
  - A record (`--ownership`) belongs to the user of the VMM.
- The user of the VMM needs the group of `/dev/kvm`, which is usually `kvm`. It gets this group and its primary one, and no others.
- A user is a name in `/etc/passwd`, or two numbers, `UID:GID`. Use numbers for users that come from somewhere else, such as LDAP.
- Of the environment, `tivisor` gets only `MALLOC_ARENA_MAX` and `GLIBC_TUNABLES`.

## Operate the VM

Run the commands as the operator, not as root and not as the user of the VMM:

```sh
setpriv --reuid tiop-vm1 --regid tiop-vm1 --clear-groups tivisor status --api /run/tivisor-vm1/api
```

`save`, `console`, `resume`, `terminate` and the others work in the same way. `tivisor save` needs a directory that belongs to the operator. Whoever is in the primary group of the operator can connect to the socket, but gets no answer.

## Restoring a VM

The operator owns what `tivisor save` creates, and the VMM must not read it: the files contain all of the memory of the guest, also its keys. So `tivisor-launch --saved DIR` opens the files with the rights of the operator, and gives them to `tivisor restore`, which can only read them.

Create the directory as root if the operator may not do that. It is empty and belongs to the operator:

```sh
install -d -m 0711 /var/lib/tivisor /var/lib/tivisor/vm1
install -d -m 0700 -o tiop-vm1 -g tiop-vm1 /var/lib/tivisor/vm1/saved
sync /var/lib/tivisor/vm1
setpriv --reuid tiop-vm1 --regid tiop-vm1 --clear-groups \
    tivisor save /var/lib/tivisor/vm1/saved --api /run/tivisor-vm1/api --terminate
```

When no process of the VM is left, remove [the socket](#the-socket-stays-after-the-vm) and create the tap again. Then start the VM as above, but with `--saved` before `--`, and `restore` instead of `run`:

```sh
systemd-run --unit tivisor-vm1 -p MemoryMax=2336M -p MemorySwapMax=0 -p CPUQuota=200% -p TasksMax=1024 \
    /usr/local/bin/tivisor-launch \
    --vmm-user tivisor-vm1 --vmm-group kvm \
    --operator-user tiop-vm1 --api /run/tivisor-vm1/api \
    --saved /var/lib/tivisor/vm1/saved \
    --tap lan=vm1-tap0 \
    --block data=/dev/vg0/vm1 \
    -- /usr/local/bin/tivisor restore \
    --disk-with fd=@data \
    --nic-with mac=52:54:00:12:34:56,mtu=@lan,fd=@lan
```

- Give neither a directory nor `--saved-with` after `--`: `tivisor-launch` adds `--saved-with` itself. What else `restore` needs is in [Restoring a saved VM](save-restore.md#restoring-a-saved-vm).
- **`--saved` does not make a second restore safe.** Do not use the same saved VM again after the guest has run, and do not let anything start this again automatically. [Restoring a saved VM](save-restore.md#restoring-a-saved-vm) explains when it can be used again.
- If `tivisor-launch` or `tivisor` refuses the files, the exit code is 1, and the saved VM and the disks have not changed. **If `tivisor` has refused them, the socket is still there,** and stops the next start. See [when you may remove it](#the-socket-stays-after-the-vm).

`tivisor-launch` refuses the saved VM unless all of this is true:

- `DIR` is an absolute path without links. Every directory on the way belongs to root or the operator, and nobody else may write to it, except for one such as `/tmp`.
- `DIR`, `ram` and `state` belong to the operator, and nobody else may write to them. A group that may write counts too.
- `ram` and `state` are regular files, and not links.

`tivisor save` creates files that only the operator can read. `tivisor-launch` does not check whether others can read them, so keep it like that.

**If you copy the files as root, the copies belong to root and are refused.** So give them to the operator. Do this only with a copy that you make yourself, for example with these commands. `vm1` and all directories above it have to belong to root, and nobody else may be able to write to them. `copy` must not exist yet, and `/backup/saved` is what you copy:

```sh
mkdir -m 0700 /var/lib/tivisor/vm1/copy
cp -T /backup/saved/ram /var/lib/tivisor/vm1/copy/ram
cp -T /backup/saved/state /var/lib/tivisor/vm1/copy/state
chmod 0600 /var/lib/tivisor/vm1/copy/ram /var/lib/tivisor/vm1/copy/state
chown -h tiop-vm1:tiop-vm1 /var/lib/tivisor/vm1/copy/ram /var/lib/tivisor/vm1/copy/state
chown -h tiop-vm1:tiop-vm1 /var/lib/tivisor/vm1/copy
```

**Keep this order: the directory is the last one.** As soon as it belongs to the operator, the operator can replace the files in it by links to other files of the host. After that, do not use `chmod`, `chown` or `cp` in it as root.

## The socket stays after the VM

`tivisor` cannot remove the socket, because it belongs to root. While the file exists, the next start is refused, and changes nothing. This is also so if a start fails late, and then a message says it.

**Remove the file only when no process of the VM is left.** Otherwise two VMs could use the same disks. With systemd, that is when the control group of the service is gone, or when its file `cgroup.events` says `populated 0`. A service that has failed, a connection that is refused, or a lock that is free does not show it.

**With `RuntimeDirectory=`, systemd removes the socket when the service ends, also if a process is left.** So the socket cannot stop the next start then. Check that the control group is empty (`populated 0`, or gone) before every start in this case too.

## Processes that are left

`tivisor-launch` refuses to start if a process of the user of the VMM exists, and shows its number. It could be the last VMM, and it could take over the new one while that starts. This is why every VM needs a user of its own. `tivisor-launch` tries again for one second before it refuses, so the end of the last VM is normally no problem.

**A process in a container counts too, if it has the same number as user.** Programs in containers often use numbers such as 1000. So give each VM a number that nothing else on the host uses, also not in a container. If a user namespace gives other numbers to the container, those that the host shows matter.

The message may also say that `/proc` does not show the processes. Then the kernel counts one, but its number is not known, for example because it always starts another one and ends. A process that has ended also counts until its parent has waited for it. Stop what has started the process, or restart the host.

This does not replace the check of the control group. It cannot find:

- a process outside of a container in which you run `tivisor-launch`, or in a container with other user IDs
- a process that starts after the check
- a process with another user that has the disks open

If `/proc` does not show all processes, the start is refused too. So do not use `ProtectProc=` for the service, nor `SecureBits=`, which could let privileges stay. The start is also refused if `/proc/sys/fs/suid_dumpable` is 1.

## Paths that only root can change

`tivisor-launch` opens the socket and the block devices as root. (For a saved VM, [the operator counts too](#restoring-a-vm).) So it refuses a path if somebody else could replace a part of it:

- Every directory of the path has to belong to root, and only root may write to it. Links to directories are refused. A directory such as `/tmp`, where everybody can create files, can be on the way, but not at the end.
- A block device can be a link, as in `/dev/disk/by-id`. The place to which it leads needs the same conditions.
- The directory of the socket must not have the setgid bit or a default access control list. Both could let others connect.

A name must not depend on what is on the disk. Otherwise a guest could change its own disk, and get the disk of another VM at the next start:

| Name | |
|---|---|
| `/dev/disk/by-id/…`, `/dev/disk/by-path/…` | Can be used, except for `lvm-pv-uuid-…`, `md-uuid-…` and `md-name-…` |
| `/dev/VG/LV`, `/dev/mapper/NAME` | Can be used. **The LVM of the host must not look into the disks of the guests,** for example with a filter in `lvm.conf`. Otherwise a guest can create the same name |
| `/dev/sdb` and so on | Can be used, with a warning: after a restart of the host, it can be another disk |
| `/dev/md0` and so on | Can be used, with a warning. **The md of the host must not look into the disks of the guests,** for example with `AUTO -all` in `mdadm.conf` and a line for each array of the host. Otherwise a guest can create an array that gets this name |
| Others in `/dev/disk`, such as `by-uuid` and `by-label`, `/dev/md/…` and `/dev/bcache/…` | Refused |

If the name is a link, this is also true for each name to which it leads. The tests of TiVisor have not checked the settings of LVM and md that are examples here. Follow the documentation of your distribution, and check that the host does not show what a guest has created on its disk.

A block device that the host has mounted, or that another VM uses, is refused too.

## If there is no limit

Without limits, one VM can use up what the host has, so `tivisor-launch` refuses to start it. There are two different messages:

- **"there is no limit for memory":** set one, or accept that there is none with `--no-limit memory`.
- **"it is not known whether there is a limit for memory":** a part of the control groups cannot be seen, for example in a container. If you have set the limit outside, use `--limit-set-outside memory`. Nobody checks that.

If the memory of the host runs out, the kernel ends some program. `tivisor-launch` warns if a negative `oom_score_adj` would protect the VMM at the cost of others. It does not change the value.

Both arguments exist for `memory`, `tasks` and `cpu`, one at a time.

## Without root

`tivisor-launch --same-user --share-network -- /usr/local/bin/tivisor run …` also works for an ordinary user, for example in a container. **It separates nothing:** the VMM has the same user and the same network as you. It only checks the limits, passes the devices and removes the environment.

## If the session keyring stays

The VMM normally gets a new, empty session keyring. A container can forbid that. If the usual ways to read keys are forbidden too, `tivisor-launch` warns and continues. This does not show that no other way exists. If whoever starts the VM has secrets in this keyring, start it from a session without them.

## Exit codes

Until `tivisor` runs, these are from `tivisor-launch`. Later, they are [those of `tivisor`](running.md).

| Code | Meaning |
|---|---|
| 1 | Something has failed. The VM has not started, and none of its data have changed |
| 2 | The same, because the arguments are wrong |
| 3 | A defect of `tivisor-launch`. The VM has not started |
