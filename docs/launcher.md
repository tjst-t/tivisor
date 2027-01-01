# Starting the VMM as a user of its own

**This is experimental.** `tivisor-launch` starts `tivisor` with a user, a network namespace and open devices, so that a guest that has taken over `tivisor` can reach less of the host. Its arguments can change in any version. What is missing:

- It is not in the archive of a release. Build it from the source: `cargo build --release`.
- If `tivisor-variables` ends while the VM runs, the VM ends too. It cannot be started again for the same VM.

For most VMs, [the services for systemd](systemd.md) are easier, and need no program that runs as root. For a VM that keeps its UEFI variables, there are [services that use `tivisor-launch`](systemd.md#a-vm-that-keeps-its-uefi-variables), so you do not need the commands on this page.

## Install the programs

**Build them as an ordinary user, but do not use them from `target/`.** Whoever can write there could replace them. Install copies that only root can change, and use those:

```sh
sudo install -o root -g root -m 0755 target/release/tivisor target/release/tivisor-launch \
    target/release/tivisor-variables /usr/local/bin/
```

`tivisor-launch` refuses the program after `--` if another user could replace it, because that program gets the disks and the network of the VM. The same is true for `tivisor-variables`. The message says which part of the path is the problem:

- Every directory of the path belongs to root, and only root can write to it. A directory such as `/tmp`, where everybody can create files, can be on the way, but the program cannot be directly in it.
- The program is a regular file that belongs to root, and only root can write to it. A group that may write counts too.
- The program itself can be a link. Then all of this is also true for the place to which it leads. A link to a directory is refused, such as `/bin` on many systems. Write the path without it, for example `/usr/bin/…`. If `/usr/local` is a link on your host, the same is true for the paths in the examples here.

**If a program is refused because of its owner or its permissions, install it again with the command above,** and do not correct the old file. `install` creates a new file. Whoever has opened the old one for writing before could still change it.

If a group can write to `/usr/local/bin` on your host, use another directory. A program in a home directory is refused too, if root starts it. [Without root](#without-root), files and directories can also belong to you. A program that you have built may be refused then too: where the umask is 0002, as on Ubuntu, your group can write to `target/` and to the programs in it. The copies from the command above work in this case as well.

Distributions that put programs into other places, such as NixOS, have not been tested.

**`tivisor-launch` cannot check itself,** so whoever starts it as root has to use a path that only root can change. It also does not check the libraries that `tivisor` loads, or, if you write a script instead of `tivisor`, the interpreter of the script and what the script starts.

## What it does

It starts as root, prepares what follows, and then becomes `tivisor`. While the VM runs, no process of TiVisor is root.

1. It checks that the memory, the number of tasks and the CPU time of the VM are limited, that nobody else can replace the programs, and that no process of the user of the VMM is left, nor of the user of `tivisor-variables`.
2. It creates the socket for the API.
3. If the VM keeps its [UEFI variables](#uefi-variables), it starts `tivisor-variables keep` as another user. That has a child process with the same user, which uses the variables.
4. It opens the taps and the block devices, and before them the files of a saved VM.
5. It moves into a new network namespace, which has no interfaces.
6. It becomes the user of the VMM, and gives up all privileges.
7. It becomes `tivisor`, with the same process ID.

## Start a VM

Each VM needs two users that nothing else uses: one for the VMM, and one for whoever operates the VM. As root:

```sh
useradd --system --user-group --shell /usr/sbin/nologin tivisor-vm1
useradd --system --user-group --shell /usr/sbin/nologin tiop-vm1
ip tuntap add vm1-tap0 mode tap user tivisor-vm1 vnet_hdr
ip link set vm1-tap0 up
install -d -m 0711 /run/tivisor-vm1
```

Create the tap again before every start, with `ip tuntap del vm1-tap0 mode tap` and the two commands above. A VMM that a guest has taken over can change the settings of its tap, such as its owner, and these stay for the next start. The new tap has no [speed limits](running.md#limit-the-speed-of-a-network-interface) until you set them again.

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

## UEFI variables

A VM can keep its [UEFI variables](uefi-variables.md) in a directory, the store. Another process, `tivisor-variables`, is the only one that uses it. With a user of its own for this process, a guest that has taken over `tivisor` can neither read nor write the files of the store. It can still change variables that need no signature, such as the boot order. `tivisor-launch` starts this process and connects the two.

This VM needs a third user, and a store and a record that fit to each other. As root, for a new VM:

```sh
useradd --system --user-group --shell /usr/sbin/nologin tivars-vm1
(
    set -e
    install -d -m 0711 /var/lib/tivisor /var/lib/tivisor/vm1
    install -d -m 0700 -o tivars-vm1 -g tivars-vm1 /var/lib/tivisor/vm1/variables
    sync /var/lib/tivisor/vm1
    generation=$(setpriv --reuid tivars-vm1 --regid tivars-vm1 --clear-groups \
        tivisor-variables create /var/lib/tivisor/vm1/variables --template none)
    tivisor ownership create /var/lib/tivisor/vm1/ownership --variables "$generation"
    chown -R tivisor-vm1:tivisor-vm1 /var/lib/tivisor/vm1/ownership
)
```

Then start the VM as above, with these arguments in addition. The memory is 64 MiB more, so `-p MemoryMax=2400M`. The firmware is [the image that keeps variables](uefi-variables.md#start-a-vm-that-keeps-its-variables):

```sh
    --variables-user tivars-vm1 --variables /var/lib/tivisor/vm1/variables \
    ... \
    -- /usr/local/bin/tivisor run ... \
    --firmware /usr/local/share/tivisor/OVMF-variables.fd \
    --ownership /var/lib/tivisor/vm1/ownership --ownership-claim continues
```

- **Do not write `--variables-with` yourself.** `tivisor-launch` adds it.
- **For `tivisor restore`, add `--for-restore` before `--`,** and only for that. [Saving and restoring](uefi-variables.md#save-and-restore-such-a-vm) explains what it allows. `--new-store` in addition means that the store is a new, empty directory.
- **`tivisor-launch` starts the `tivisor-variables` that is next to `tivisor`,** in the directory of the path after `--`. If that path is a link, the directory of the link counts, and not the one to which it leads. [The same conditions](#install-the-programs) as for `tivisor` are true for it. Install both programs from the same version.
- The store belongs to the user of `tivisor-variables`, and has the permissions `0700`. If they are wrong, [these steps](uefi-variables.md#if-the-owner-or-the-permissions-of-the-store-are-wrong) correct them. The directories of its path belong to root or that user, and only their owner may write to them. **Do not put the store into a directory that belongs to the user of the VMM.** Links are refused.
- All three users are different, and each VM has its own ones. The operator also needs a primary group of its own.
- `tivisor-variables` gets no other group, no network, no variables of the environment, and at most 64 MiB of address space.
- **If the process with the variables ends or does not answer while the VM runs, the VM ends** with the exit code 3. Start it again in the usual way. With `--failure-timeout 600` for `tivisor`, and `--api` and `--operator-user` for `tivisor-launch`, the VM waits 600 seconds instead, and the operator can start the guest again with `tivisor reset`: see [what to expect](uefi-variables.md#if-the-process-with-the-variables-fails).
- After the VM, the processes with the variables end by themselves, normally at once. If a disk does not answer, this can take up to 40 seconds, and longer if not even the kernel can end them. Until then, the next start is refused, and changes nothing.

## The socket stays after the VM

`tivisor` cannot remove the socket, because it belongs to root. While the file exists, the next start is refused, and changes nothing. This is also so if a start fails late, and then a message says it.

**Remove the file only when no process of the VM is left.** Otherwise two VMs could use the same disks. With systemd, that is when the control group of the service is gone, or when its file `cgroup.events` says `populated 0`. A service that has failed, a connection that is refused, or a lock that is free does not show it.

**With `RuntimeDirectory=`, systemd removes the socket when the service ends, also if a process is left.** So the socket cannot stop the next start then. Check that the control group is empty (`populated 0`, or gone) before every start in this case too.

## Processes that are left

`tivisor-launch` refuses to start if a process of the user of the VMM exists, and shows its number. It could be the last VMM, and it could take over the new one while that starts. This is why every VM needs a user of its own. `tivisor-launch` tries again for one second before it refuses, so the end of the last VM is normally no problem.

The same is true for the user of `tivisor-variables`. That process first completes what it writes, so `tivisor-launch` waits up to five seconds for its end.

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

`tivisor-launch --same-user --share-network -- /usr/local/bin/tivisor run …` also works for an ordinary user, for example in a container. **It separates nothing:** the VMM has the same user and the same network as you. It only checks the limits and [the place of the programs](#install-the-programs), passes the devices and removes the environment. `--variables STORE` works without `--variables-user` then, and `tivisor-variables` has your user too: whoever takes over the VMM can change the store.

It cannot be used in a user namespace that has no number for root of the host, for example a container without root that knows only your own user. There, the directory `/` seems to belong to the user 65534, so [every program is refused](#install-the-programs), also one that was installed correctly.

## If the session keyring stays

The VMM normally gets a new, empty session keyring. A container can forbid that. If the usual ways to read keys are forbidden too, `tivisor-launch` warns and continues. This does not show that no other way exists. If whoever starts the VM has secrets in this keyring, start it from a session without them.

## If the exit code is 3

This is about an exit code 3 with the message `tivisor-launch: the VM has not started`. Without this message, the exit code is [that of `tivisor`](running.md), and the guest may have run.

The guest has not run, and `tivisor-launch` has not changed the disks, the record or a saved VM. **But a process may be left,** because `tivisor-launch` could not find out that it has ended. The message has its number if `tivisor-launch` knows it. `A process with the UEFI variables may still exist` means one that `tivisor-variables` has started. Usually it waits for a disk that does not answer. The socket of the API can be left too.

**The same is true, without a message, if a signal has ended `tivisor-launch` before `tivisor` runs,** for example Ctrl+C or SIGTERM: after a failure, `tivisor-launch` can wait up to 45 seconds for the end of `tivisor-variables`, and the signal ends this wait.

**So do not simply start the VM again, and do not let anything do it automatically** (for systemd, no `Restart=`):

1. Find out whether a process is left. With systemd, none is left when the control group of the service is gone, or when its file `cgroup.events` says `populated 0`. A service that has failed or a lock that is free does not show it.
2. If one is left, wait for its end. If it does not end, find out what it waits for, such as a file system that does not answer. If that cannot be repaired, restart the host. Do not use the store, the disks or copies of them for another VM before that.
3. If the socket is still there, [remove it](#the-socket-stays-after-the-vm).
4. Start the VM again in the same way.

After a defect, please report it with the messages.

## Exit codes

Until `tivisor` runs, these are from `tivisor-launch`. Later, they are [those of `tivisor`](running.md).

| Code | Meaning |
|---|---|
| 1 | Something has failed. The VM has not started, none of its data have changed, and no process of `tivisor-launch` is left |
| 2 | The same, because the arguments are wrong |
| 3 | The VM has not started, but a process may be left, or this is a defect of `tivisor-launch`. [What to do](#if-the-exit-code-is-3) |
