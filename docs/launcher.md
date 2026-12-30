# Starting the VMM as a user of its own

**This is experimental.** `tivisor-launch` starts `tivisor` with a user, a network namespace and open devices, so that a guest that has taken over `tivisor` can reach less of the host. Its arguments can change in any version. What is missing:

- It is not in the archive of a release, and the examples for systemd do not use it. Build it from the source: `cargo build --release`.
- It cannot start `tivisor-variables`, so a VM with `--variables-with` cannot use it yet.
- It can start `tivisor restore`, but only if the user of the VMM can read the saved VM. That is not so after a save by the operator, who owns the files.

For most VMs, [the services for systemd](systemd.md) are easier, and need no program that runs as root.

## What it does

It starts as root, prepares what follows, and then becomes `tivisor`. While the VM runs, no process of TiVisor is root.

1. It checks that the memory, the number of tasks and the CPU time of the VM are limited.
2. It creates the socket for the API.
3. It opens the taps and the block devices.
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
- **`tivisor` opens all other files itself,** such as the firmware, a kernel or a disk that is a file. So the user of the VMM needs the permission for them. Only this user should be able to write to them.
- The user of the VMM needs the group of `/dev/kvm`, which is usually `kvm`. It gets this group and its primary one, and no others.
- A user is a name in `/etc/passwd`, or two numbers, `UID:GID`. Use numbers for users that come from somewhere else, such as LDAP.
- Of the environment, `tivisor` gets only `MALLOC_ARENA_MAX` and `GLIBC_TUNABLES`.

## Operate the VM

Run the commands as the operator, not as root and not as the user of the VMM:

```sh
setpriv --reuid tiop-vm1 --regid tiop-vm1 --clear-groups tivisor status --api /run/tivisor-vm1/api
```

`save`, `console`, `resume`, `terminate` and the others work in the same way. `tivisor save` needs a directory that belongs to the operator. Whoever is in the primary group of the operator can connect to the socket, but gets no answer.

## The socket stays after the VM

`tivisor` cannot remove the socket, because it belongs to root. While the file exists, the next start is refused, and changes nothing. This is also so if a start fails late, and then a message says it.

**Remove the file only when no process of the VM is left.** Otherwise two VMs could use the same disks. With systemd, that is when the control group of the service is gone, or when its file `cgroup.events` says `populated 0`. A service that has failed, a connection that is refused, or a lock that is free does not show it.

A service with `RuntimeDirectory=` lets systemd remove the socket.

## Paths that only root can change

`tivisor-launch` opens the socket and the block devices as root. So it refuses a path if somebody else could replace a part of it:

- Every directory of the path has to belong to root, and only root may write to it. Links to directories are refused. A directory such as `/tmp`, where everybody can create files, can be on the way, but not at the end.
- A block device can be a link, as in `/dev/disk/by-id`. The place to which it leads needs the same conditions.

A name must not depend on what is on the disk. Otherwise a guest could change its own disk, and get the disk of another VM at the next start:

| Name | |
|---|---|
| `/dev/disk/by-id/…`, `/dev/disk/by-path/…` | Can be used, except for `lvm-pv-uuid-…`, `md-uuid-…` and `md-name-…` |
| `/dev/VG/LV`, `/dev/mapper/NAME` | Can be used. **The LVM of the host must not look into the disks of the guests,** for example with a filter in `lvm.conf`. Otherwise a guest can create the same name |
| `/dev/sdb`, `/dev/md0` and so on | Can be used, with a warning: after a restart of the host, it can be another disk |
| Others in `/dev/disk`, such as `by-uuid` and `by-label`, and `/dev/md/…` | Refused |

A block device that the host has mounted, or that another VM uses, is refused too.

## If there is no limit

Without limits, one VM can use up what the host has, so `tivisor-launch` refuses to start it. There are two different messages:

- **"there is no limit for memory":** set one, or accept that there is none with `--no-limit memory`.
- **"it is not known whether there is a limit for memory":** a part of the control groups cannot be seen, for example in a container. If you have set the limit outside, use `--limit-set-outside memory`. Nobody checks that.

Both arguments exist for `memory`, `tasks` and `cpu`, one at a time.

## Without root

`tivisor-launch --same-user --share-network -- /usr/local/bin/tivisor run …` also works for an ordinary user, for example in a container. **It separates nothing:** the VMM has the same user and the same network as you. It only checks the limits, passes the devices and removes the environment.

## Exit codes

Until `tivisor` runs, these are from `tivisor-launch`. Later, they are [those of `tivisor`](running.md).

| Code | Meaning |
|---|---|
| 1 | Something has failed. The VM has not started, and none of its data have changed |
| 2 | The same, because the arguments are wrong |
| 3 | A defect of `tivisor-launch`. The VM has not started |
