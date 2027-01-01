# Saving and restoring a VM

The commands on this page need `tivisor` in the `PATH`, see [the README](../README.md#get-tivisor).

**The safe way** is to end the VM together with the save, and to restore it once, with the same disks:

```sh
tivisor save --api PATH saved-vm --terminate
tivisor restore saved-vm --disk disk.raw        # the same disks and network interfaces as before
```

- Do not start the VM from its disks between the two commands, and do not change the disks.
- If `tivisor save` does not end with 0, read its message. It says what to do. The details are below.
- Wait until the process of the saved VM (`tivisor run`) has ended too, before you restore it.
- **Restore the same data only once.** Try again only if every earlier attempt with these data has ended with 1 or 2. After any other end, do not use them again, even if a later attempt ends with 1. The only exception needs an ownership record, and is at the end of this page.
- An [ownership record](#preventing-that-a-vm-runs-twice) finds most mistakes with this. The [units for systemd](systemd.md) do these steps for you.

## Saving a VM

`tivisor save` stores a running or paused VM in a directory. The VM needs `--api`.

```sh
tivisor save --api /run/vm1/api saved-vm --terminate
```

It creates the directory `saved-vm`, but not the ones above it, and writes the files `state` and `ram`. The file `ram` can be as large as the RAM of the VM; parts that the guest has never used need no space. When the command and `tivisor run` have ended, [restore](#restoring-a-saved-vm) the VM.

- **Without `--terminate`, the VM stays paused.** You can then copy its disks, because nothing writes to them any more. After that, use either `tivisor resume`, or the command that `tivisor save` has printed as its last line. It is `tivisor terminate` with `--instance` and `--unchanged-since`, and it only ends the VM if it has done nothing since the save. **If it refuses to do this because the VM has continued, was reset or has failed, do not use the copies:** they may not fit to the saved VM. The same is true if it does not know the job, which can happen if somebody else has saved the VM since then. It is also true if the process of the VM is gone or cannot be reached, if another process has its socket, and with exit code 4. Nobody can tell in these cases whether the VM has run after the save, so do not use its disks with the saved VM either. The only exception: if the same command succeeds when you repeat it, or has succeeded before and nothing has used the disks since then, the VM has not run. It can fail although the VM is still there, for example if the path for `--api` is wrong. **If the VM has ended and this command has never succeeded, do not use the saved VM: start it from its original disks with `tivisor run`.** This does not apply if `tivisor save` has said that the VM ends and has done nothing since the save: then the saved VM fits to its disks, and there is no command to run. If another process has the socket, first check that its VM does not use the same disks, for example because it continues the saved VM. If every start of this VM uses the same [ownership record](#preventing-that-a-vm-runs-twice), and nothing else has changed the disks, first try `tivisor restore` with `--ownership-claim continues`: it refuses if the saved VM may not have the last state, and tells how to go on. **Once the VM has run again, do not restore the saved one with the same disks,** but only with the copies from the pause. If somebody else has already continued or reset the VM when the command ends, a warning says so, and the exit code is still 0. The saved VM does not fit to its disks then, also if the VM is paused again. `tivisor terminate` without `--unchanged-since` ends the VM in any case, and then you do not learn whether somebody has continued it while you were copying.
- **With `--terminate`, the VM only ends if it has done nothing since the save, and if nobody is saving it again.** Otherwise it stays as it is, and the exit code is 3.
- **The files contain everything that the guest has in its memory, also its keys and passwords.** Only the user can read them. An existing directory keeps its permissions.
- While the files are written, their names are `state.partial` and `ram.partial`. They get the right names when both are complete and stored, so a directory with `state` and `ram` always has a complete VM, also after a power failure of the host. Files with these names are never overwritten: use a new directory for each save.
- If a save fails, for example because the disk is full, its files are deleted and the VM continues as before. If only the last step fails, which gives the files their names, they stay, and the exit code is 4: somebody could end the VM, and they would be the only copy of its memory. If `tivisor save` is killed, it cannot delete its files either. The next save into this directory then refuses to start and names the file. The save itself goes on in the process of the VM, so the VM can be paused then: `tivisor status` shows this, and `tivisor resume` continues it.
- **Delete files that end with `.partial` only when a later save of the same VM (the same instance in tivisor status), which began after the save of these files, has ended with exit code 0 or 3.** An earlier save is not enough: the files can have a newer state of the VM. A VM that you have started again, also from the same disks, is another instance, and its saves do not replace these files. If there is no such save, and the VM cannot be saved again or does not exist any more, delete them only when a restored VM has continued from them, or when you do not need the memory of the guest any more. There are two other exceptions: exit code 5, at the end of this point, and a VM that you have continued yourself, below. The files can contain secrets. If that VM has ended, they can be complete and the only copy of its memory. Compare the instance in `tivisor status` with the one in the message, because another VM can have the same socket later. While that VM exists, do not rename them, and do not end it: wait until no save uses them any more, save it again to a new directory, and delete them when the new save has ended with exit code 0 or 3. A VM that has failed cannot be saved again, so keep them then. If it has ended and you do not know whether it has run after the save, start it from its original disks instead. Only if you know that it has not run, give the files their names as described below, and use `tivisor restore`. **Nothing only checks the files:** `tivisor restore` refuses them if they are not complete, but otherwise it continues the VM at once. You can also delete them if `tivisor run` or `tivisor restore` has ended with exit code 5, and its warning says that the VM ended during a save: the files of that save are not usable then.
- **If the message says that at least one of the files was not found again,** another program has probably deleted, moved or replaced it. If `tivisor status` still shows the instance in the message, do not end that VM, because only it has the memory of the guest. Save it again to another directory, which no other program changes. If it does not, the VM can have ended: keep what is left, and look for the missing file, because the two can be the only data of the guest. A VM that has failed cannot be saved again, so do the same then. Delete the files that are left only when a later save of the same VM (the same instance in tivisor status), which began after the save of these files, has ended with exit code 0 or 3. If there is no such save, and the VM cannot be saved again or does not exist any more, delete them only when a restored VM has continued from them, or when you do not need the memory of the guest any more.
- **If the message says that the VM was saved, but that the last step has failed, the files are complete.** There are these ways to go on:
  - **If the VM ends,** it cannot be saved again. The message then says whether it has done nothing since the save. If it cannot tell this, run the command in the last line of the message at once, before you do anything with the files: if it succeeds, the VM has not run. Delete the files when a restored VM has continued from them, or when you do not need the memory of the guest any more.
  - **If the VM is still paused,** you can save it again to a new directory. Delete the files of the failed save only when the new one has ended with exit code 0 or 3: until then, they are the only saved data. You can also continue the VM with `tivisor resume`. The files do not fit to its disks any more after that, so delete them, unless you have copied the disks during the pause.
  - **To use the files,** move `ram.partial` to the name `ram`, and run `sync ram .` in that directory. Then move `state.partial` to the name `state`, and run `sync state .`. At the end, run `sync ..`, so that the directory itself is stored too. Do this in this order, so that `state` only exists together with its `ram`. `mv` overwrites files without asking: if another file has one of these names, move both files to a new directory on the same file system instead, and do all of this there. If one of the two `.partial` files is missing, it already has its name and only needs the `sync`. If `sync` reports an error, the file is not stored safely, so do not end the VM. **Before you restore the VM, make sure that its disks, or the copies that you use, are as they were at the save:** the VM must not have run between the save and the copy, and nothing else may have written to them. `tivisor restore` checks that `state` and `ram` belong together, but it does not find every change of the disks. If the VM has ended and you do not know whether it ran after the save, nothing can tell you later whether the files still fit. If the VM is still paused, end it only after the files have their names, with the command in the last line of the message.
- **The message shows the ID of the saved data,** the same one that `tivisor saved show` prints for the directory, and that an [ownership record](#preventing-that-a-vm-runs-twice) has. It helps you to find these data again if a later message names an ID. The ID does not tell whether the data are the newest ones, or whether they fit to the disks. If the files could not get their names, the message shows it too: it then only tells which save the files are from, not that you can use them. There is no ID if the VM was started by TiVisor 0.1.0.
- The guest stands still for the whole time. That is mostly the time to write its RAM. `--timeout-seconds N` (60 by default) only limits how long it takes to stop the VM, to flush its disks and to record a few hundred blocks of each, which `tivisor restore` compares.
- Ctrl-C, SIGTERM or SIGHUP cancels the save. If it is too late for that, the files stay, and the VM is not ended even with `--terminate`. A second signal ends the command at once, but the save can go on in the process of the VM.
- **A warning about disks that could not be flushed** means that data can be missing there that the guest believes to be written, in this VM and in the saved one. The VM is then not ended, so that you can decide what to do.
- **A warning that only some blocks of a disk were recorded** means that the disk was too slow or could not be read. The saved VM is complete, but `tivisor restore` finds a wrong or changed disk less often. If it says that no block was recorded, `tivisor restore` does not compare that disk at all, so make sure yourself that it is the right one and has not changed.

| Exit code | Meaning |
|---|---|
| 0 | The files are complete. The VM is paused, or ends with `--terminate` |
| 1 | There is no saved VM. The message tells the reason and what the VM does |
| 2 | The command line is wrong |
| 3 | **The files are complete,** but this command has not ended the VM although you gave `--terminate`. The message tells the reason. The VM can also be gone already. Then the message says that it has done nothing since the save, or that nobody knows this, and what to do. If the VM has continued since the save, do not restore the saved one with its disks as they are now |
| 4 | Nobody knows whether the VM was saved, for example because its process was killed, or whether it has ended. Also if the files could not get their names, for example because another program has changed them. The message tells which. Files that could still be needed are not deleted. Also if there is no saved VM, but `state` or `ram` could not be deleted |
| 129, 130, 143 | SIGHUP, SIGINT or SIGTERM canceled the save. There is no saved VM |

## Restoring a saved VM

`tivisor restore` continues a VM where it was saved: its guest does not start again, and its programs and open files are still there. **A guest without the driver `vmgenid`, for example the cloud image of Ubuntu 24.04, does not create new random seeds after this;** see the VM Generation ID below. This continues the VM that `tivisor save` has stored in `saved-vm`. The files are from [the example](running.md#example), which needs the source of TiVisor:

```sh
tivisor restore saved-vm \
    --kernel .tmp/test-kernel/vmlinuz \
    --initramfs .tmp/example.cpio.gz \
    --cmdline "console=ttyS0 panic=-1" \
    --disk disk.raw
```

The number of vCPUs, the size of the RAM, the UUID and the serial number come from the saved VM. Everything that is outside the VM has to be given again:

- **Disks and network interfaces:** the same `--disk`, `--read-only-disk`, `--disk-with`, `--nic` and `--nic-with`, in the same order. It does not matter whether a disk or a tap was a name before and is [a descriptor](running.md#files-that-are-already-open) now, or the other way round. The options `read-only` and `discard` of `--disk-with` have to be the same too, but `io-threads` can be different. `tivisor restore` refuses another number, kind of disk, size, MAC address or MTU. If the MTU differs, first check that it is the right tap. With `--nic`, the MTU is the one of the tap, so set it there. With `--nic-with`, it is the number in the argument, so correct `mtu=`, and check that the tap really has this MTU too. **Each disk must have exactly the content of the moment of the save.** With any other content, the guest destroys its file system, because it still knows the old one. `tivisor restore` compares a few hundred blocks of each disk with checksums from the save, and refuses the disk if one is different. This finds most mistakes, for example two disks of the same size in the wrong order, or a disk that a VM has used after the save. For a block device with the option `discard`, it compares only blocks that the guest has written completely, so it finds fewer of them. **It cannot find all of them,** for example a few seconds of use after the save. So it also prints which file each disk of the guest gets, for example `PCI slot 2 of the guest has --disk "disk.raw"`, before the guest runs. It does not wait for an answer, so check the order before you start it. The first disk is in slot 2, and the order has to be the one of the saved VM.
- **The files of the saved VM:** its directory, or `--saved-with ram-fd=M,state-fd=N` with [the open files](running.md#files-that-are-already-open) if the user of TiVisor may not open them.
- **Kernel, initramfs and command line:** the same as for the saved VM. The guest does not need them until its next restart, and `tivisor restore` does not compare them.
- **A VM that was started with `--firmware`** needs none of these three, and no `--firmware` either. The saved VM contains its firmware and its UEFI variables. It keeps this firmware, also when it restarts. To use a new image, turn the VM off and start it with `tivisor run`. As always, a restart removes the variables. Only a VM that was started with `--variables-with` keeps them, and needs [more arguments](uefi-variables.md#save-and-restore-such-a-vm).
- **`--memory-allocation`** can be different from the saved VM: any saved VM can continue in pages of any kind. For `hugetlb-2m` and `hugetlb-1g`, its RAM has to be a multiple of 2 MiB or 1 GiB, and the size cannot change.
- `--isolation` and all arguments for the management API work as for `tivisor run`. So do [signals](running.md#end-a-vm), [the console](serial-console.md) and everything else on [that page](running.md).

**Before you use this, you have to know:**

- **Only one VM may continue from the same saved data.** An [ownership record](#preventing-that-a-vm-runs-twice) prevents most mistakes. Two of them would write to the same disks, and use the same address in the network and the same keys. If you want copies, each needs its own copy of the disks and another place in the network, and programs in the guest still have the same secrets. Without the driver `vmgenid` (see below), the kernels of the copies can even produce the same random numbers, for example for new keys.
- **The saved data contain everything that the guest had in its memory, also its keys and passwords.** Keep the directory so that no other user can read it, and delete it when you do not need it any more.
- **After an update of TiVisor, you can restore your saved VMs, but not after going back to an older version.** See [Updating TiVisor](#updating-tivisor).
- **Never use the data again from which a VM has already continued.**
- **Do not change the files before the VM runs.** `tivisor` finds many kinds of damage, but not all, because the content of the RAM has no checksum. When the message `restored the saved VM` has appeared, the files are not used any more.
- The RAM has a limit, so that damaged files or a mistake do not fill the memory of the host: what the host has available, or `--max-memory-mib`. With `hugetlb-2m` and `hugetlb-1g`, that is the size of the free pages, and of those that the kernel may still add, as far as the host has memory for them. Even with `--max-memory-mib`, a restore is refused if there are not enough pages, or not enough memory to add them. This does not promise that the memory is enough. For example, the limit of a container is not seen.
- By default, the VM gets a new VM Generation ID, which tells the guest that it may be a copy. Linux then creates new random seeds, but only with the driver `vmgenid`. In Ubuntu it is in the package `linux-modules-extra`, which the cloud image does not contain. `modinfo vmgenid` in the guest shows whether it is there. Even with it, a copy is not safe by itself: programs keep what they already had in memory. `--generation-id keep` keeps the old one. This is only right if nothing else ever continues from the same data.

**Time:** by default (`--time saved`), the clock of the guest continues with the time of the save, so it is late until something corrects it, for example NTP. With `--time real`, all clocks advance by the time since the save.

- `--time real` needs the right time on both hosts. If the clock of this host is before the time of the save, a warning appears and the VM continues with the time of the save.
- With `--time real`, the guest may miss 10 minutes, including the time that it was already stopped before the save. `--max-stopped-seconds N` allows another limit. **With more than 10 minutes, Linux can return wrong times for a moment, even some that are smaller than before the save.** Programs that measure time can fail then. A warning (`the guest was stopped for`) says so, also if the guest had been stopped for that long before the save.
- With `--time real`, `kvm-clock`, which Linux can use instead of the TSC, advances at the rate that the guest has seen before. So the restore adds a small difference to the real time: at most 1 microsecond for 10 minutes if the guest has the TSC frequency of the host that saved it, otherwise less than 1 millisecond if the guest has a TSC frequency of 1 GHz or more.
- If a VM was moved to a host with another TSC frequency, `kvm-clock` of the guest goes a little faster than the clock of the host: with 2.9 GHz by 1.24 milliseconds in an hour. A restore continues from there, so the time of the guest does not go back, and the difference stays. **With version 0.1.0, `kvm-clock` went back by this difference at every restore of such a VM.** To prevent that, it is enough to restore with this version; the VM can have been saved with 0.1.0. Linux uses `kvm-clock` for a moment while it starts, and later only if someone chooses it.
  - `kvm-clock` can still go back if the vCPUs of the guest have no common clock: the host does not use the TSC as its clock, the guest has given its vCPUs different TSCs, or it uses the oldest interface of `kvm-clock`.
  - In such a VM, `kvm-clock` does not go back either if the guest turns on a CPU for the first time long after the restore, or after a restart of the VM. This is different if the VM has the TSC frequency of its host; see [Time](running.md#time).
  - On a host with Linux 6.12, the restore of such a VM also stops the guest for a moment when it continues: up to about 50 milliseconds with 8 vCPUs. This was not seen with Linux 7.0. TiVisor does the same at each restart of such a VM, but how long that takes with Linux 6.12 was not measured.
  - This was tested with Linux 6.8 as the guest, on one host that gave the VM another frequency. Windows, and a move to another physical host, were not tested.
- Linux can print a warning about `rcu_tasks` once after a large advance. This was seen when a guest was saved just after its start and then advanced by an hour. It continued to work.

**If it fails,** the exit code tells whether this attempt has left the saved data as useful as before:

| Exit code | Meaning |
|---|---|
| 1 | The VM was not restored. This attempt has not run the guest, and has changed nothing in the saved data and on the disks. Correct what the message says. If the files are damaged, another attempt fails in the same way |
| 3 | The VM may have run, and could not continue. **Do not restore the same data again:** the disks may have changed since then |

All others are the same as for `tivisor run`. **If it ends with anything but 1 or 2, do not use the data again.** This includes an end without a message, for example when the host has too little memory and kills the process (a shell shows 137). It stays so if a later attempt with the same data ends with 1, because that is only about the later attempt.

**Do not let anything start `tivisor restore` again automatically,** for example `Restart=on-failure` or `Restart=always` of systemd, or the restart policy of a container. The second start would continue from the same data with disks that the first one has changed, and destroy the file systems of the guest. The same happens if a service for `tivisor restore` starts with the host, for example after `systemctl enable`: even with `Restart=no`, every start of the host would restore the same data again.

## Updating TiVisor

To move a running VM to a new version of TiVisor, save it with the old version, install the new one, and restore it. The guest does not restart.

| The VM was saved by | It can be restored by |
|---|---|
| any version 0.N.x, for example 0.1.5 | every version 0.N.x and every version of the next series, 0.(N+1).x, **if it was released later**. 0.2.0 can only restore it if 0.1.5 was released before |
| 0.1.x | not directly by 0.3.x. Restore it with a version 0.2.x, save it again, and use that data |
| a newer version than the one that shall restore it | not promised, even if it sometimes works |
| a build from before the release of 0.1.0 | not promised |

- The dates in the [changelog](../CHANGELOG.md) show which version was released later. `tivisor saved show DIR` shows which one has saved a VM. If a restore refuses it because of the version, the message names that version too.
- **Save the VM before you replace the program.** The management API has no such promise yet, so a new `tivisor save` may not work with a VM that the old version still runs. If you have already replaced it, use the `tivisor` of the old version for that VM, for example from its archive.
- **Keep the old version until the VM runs.** If the new one refuses the saved VM (exit code 1), restore it with the old one.
- The VM keeps the hardware that it has seen from the start, also when it restarts or is saved again. To get what a new version has added, turn the guest off, and start it with `tivisor run`. A later version can drop very old hardware, and refuse these VMs. The [changelog](../CHANGELOG.md) of the series before will tell you which VMs you have to start again.
- **This is only about the version of TiVisor.** The CPU has to be the same model as before, and other settings of the host can prevent a restore too. `tivisor restore` says so and changes nothing.
- An [ownership record](#preventing-that-a-vm-runs-twice) can be used by the same versions as the saved VM.

## Preventing that a VM runs twice

Two processes with the same VM, or two restores of the same saved data, destroy the file systems of the guest. An **ownership record** prevents this for the commands that use it. It is optional. Create one for each VM, and use it for every start of this VM:

```sh
tivisor ownership create vm1.ownership
tivisor run --ownership vm1.ownership --ownership-claim continues \
    --firmware .tmp/firmware/OVMF.fd --cpus 1 --memory-mib 1024 --disk disk.raw
```

`tivisor` then refuses to start a VM that already runs on this host, and [saved data](#saving-a-vm) that do not have the last state of the VM. When the VM ends, the record tells whether it was stopped properly, and which saved data continue it.

`tivisor ownership show vm1.ownership` prints what the record says, and changes nothing:

```text
Revision:       5f0c6a1e9b7d42c88e13a0f4d2b6957c
Usage:          stopped
Host:           this
Owner number:   1
Last saved VM:  91d3e07ab2c84f56a7e0c91b3d5f2846
```

- `Usage` is `stopped`, or `in_use` if the VM runs or was not stopped properly. The record cannot tell which of these two it is.
- `Last saved VM` is the ID of the saved data with the last state of the VM, or `none`. After an end that could not be written to the record, it can be `none` although the disks fit to saved data: `tivisor` then says `The disks still fit to`, see below. `tivisor saved show` prints the ID of saved data.
- `Host` is `other` if the record belongs to another host, or if the machine ID of this host has changed. It is `unknown` if `tivisor` cannot use the machine ID of this host (`/etc/machine-id`).
- `Rolled back` is only there if somebody has registered in the record that parts of the VM were set back. It names them without spaces, for example `disks,tpm`.
- If a script reads this, it should only use the first word of a value, and ignore lines with other names. Later versions can add some.

`tivisor saved show vm1.saved` prints which saved data are in a directory, without restoring them:

```text
Saved VM:       91d3e07ab2c84f56a7e0c91b3d5f2846
Saved at:       2026-12-29T11:49:05Z
Saved by:       tivisor 0.1.0
Start:          uefi
RAM:            1024 MiB
Files:          belong together (the content of the RAM was not checked)
```

- `Saved VM` is the ID. **Compare it before you use `tivisor restore`,** which also prints it, but does not wait for an answer.
- `Saved at` is the time of the save in UTC, from the clock of the host that saved the VM. It only helps you to recognize the data. **It does not prove which of two saves is newer,** because the clock of a host can be wrong or can have been set back.
- `Saved by` is the version of TiVisor that has saved the VM. [Updating TiVisor](#updating-tivisor) tells which versions can restore it.
- `Start` is `kernel` if `tivisor restore` needs `--kernel`, and `uefi` if not.
- `Variables` is only there for a VM that [keeps its UEFI variables](uefi-variables.md#save-and-restore-such-a-vm), and has their number, as in the ownership record.
- The exit code is 0 if everything was printed. It is 1 if a file is missing, damaged or incomplete, if the two files are from different saves, or if the output cannot be printed, and 2 if the command line is wrong. The command does not find a change in the content of the RAM.
- It only reads the two files. So it does not tell whether a VM has run since the save, whether the disks fit to the data, or whether this host can restore them.

**If the record is not found,** do not simply create a new one. A new record knows nothing about the VM: `tivisor` could not notice then that the VM runs on another host, or that it was saved. Two VMs with the same disks destroy them.

1. Check the path, and whether the file system with the record is mounted. If it is not, the directory can exist and be empty.
2. If the VM has moved to this host, look for the record on the host where it ran last. The one from there refuses the VM here, and the message tells what to do.
3. **When you find it: if the VM has run in between without a record, or with another one, do not use the saved data that this record names with the disks as they are now.** The record does not know that the disks have changed. So `tivisor restore` accepts these data even with `--ownership-claim continues`, without a warning, and the old memory of the guest destroys its file systems. Give them up with `tivisor run` and `--ownership-claim rolled-back`, for one start only, or first set the disks back to the moment of the save.
4. Only a VM that has never run gets a new record at once. If yours has run before, and its record is lost or it never had one, create a record only if you are certain that the VM does not run anywhere, and that no other host can start it ([how to check it with systemd](systemd.md#if-a-process-is-left)). If it was saved when it ended last, restore it before any `tivisor run`. The conditions for that are the same as after a change of the machine ID, see below. A VM with `--variables-with` needs [other steps](uefi-variables.md#if-tivisor-refuses-to-start-a-vm). If an empty directory without a record is left, create the record in another one.

`--ownership-claim` is what you know about the disks. `tivisor` cannot find this out, and there is no default:

| Value | Meaning | VM Generation ID |
|---|---|---|
| `continues` | The disks are as they were at the last end of the VM | The one of the record. `tivisor restore` creates a new one, except with `--generation-id keep` |
| `rolled-back` | You have set the disks back to an earlier moment, for example with a snapshot | A new one, so that the guest can learn it |
| `discards-saved` | Only for a VM that [keeps its UEFI variables](uefi-variables.md), and only with `tivisor run`. It starts from its disks, also if you have set them back, and a saved VM is given up. Unlike `rolled-back`, it refuses older UEFI variables | A new one |
| `unknown` | You do not know it. Only for `tivisor run` | A new one |

**The messages about the record tell what the record says, not what has really happened.** If somebody has set back the record, for example from a backup, it is an older copy, and `tivisor` cannot notice that. So before you follow a message, check whether there are newer saved data or newer disks of the VM than those that the record knows. If there are, do not use the saved data that it names with the newer disks: that would destroy the file systems of the guest. Look for the newest record first.

**If `tivisor run` refuses because the last state is in saved data,** you have two possibilities:

1. Continue the VM: `tivisor restore` with the directory of the saved data and `--ownership-claim continues`, if nobody has changed the disks since then.
2. Give the saved data up, and start the VM without them: `tivisor run` with `--ownership-claim rolled-back`. **What the guest had in its memory is then lost, as after a power cut, and these saved data cannot be used with these disks any more.** Delete them.

**If `tivisor restore` refuses because the data do not have the last state,** the VM has run after the save, or may have done so. The message tells which. Its disks have changed since then, and the memory in the saved data does not fit to them. **First set the disks back to the moment of the save. Only then use `--ownership-claim rolled-back`.** `tivisor` believes this and cannot check it. If it is not true, the guest destroys its file systems. If you have no disks from that moment, delete the saved data and use `tivisor run`.

**If the message says that the last state is in other saved data,** first look for those. `tivisor saved show` prints the ID of the saved data in a directory. Then `tivisor restore` with their directory and `--ownership-claim continues` continues the VM. With the wrong directory, it refuses again and changes nothing. To set the disks back for older data gives the newer state up.

**After `SIGKILL` or a power cut,** the record does not say whether the VM was saved at its end, also if `tivisor save` has succeeded before. Nobody knows then whether the VM has run after the save, so `tivisor restore` refuses. Copies of the disks from after the save are only right if they were made while the VM was still paused by the save, or had ended because of it. A copy from later does not fit if the VM has continued in between. `tivisor run --ownership-claim continues` still works: it warns, and the guest starts as after a power cut. **Saved data from after the last start of the VM are then lost,** because they do not fit to the disks any more. If you need them, copy the disks before you start the VM again, also if a service manager would do that by itself.

**If your own script starts a VM, and a person should look first after every end that was not proper,** let it check `Usage` before. `tivisor run --ownership-claim continues` alone also starts a VM that was not stopped properly, and only warns. Usually, you need no script: [the services for systemd](systemd.md) and their command `tivisor-vm` also look for saved data and for processes that are left.

```sh
if [ -e vm1.saved ]; then
    echo "look at vm1.saved first: it can have the last state of the VM" >&2
    exit 1
fi
if ! record=$(tivisor ownership show vm1.ownership); then
    echo "look at the VM first: its record cannot be read" >&2
    exit 1
fi
usage=$(printf '%s\n' "$record" | awk '$1 == "Usage:" { print $2 }')
if [ "$usage" != stopped ]; then
    echo "look at the VM first: its record does not say that it was stopped" >&2
    exit 1
fi
```

- **`stopped` does not mean that the VM can start from its disks without a loss.** It can have been saved when it ended. Usually, the record then has a `Last saved VM`, and `tivisor run` refuses. But the record does not have every save, for example if it could not be written at the end, or if a VM was started without it. So look for saved data first, in every directory where you save this VM, also for files that end with `.partial`.
- If the command fails, or if `Usage` is missing or has another value, do not start the VM either. Later versions can have other values.
- The check does not replace the record: two scripts can read `stopped` at the same time. So also give `--ownership` to `tivisor run`, which then refuses the second start.

**You also have to know:**

- **This only protects against commands that use the record.** `tivisor run` without `--ownership`, other programs that use the disks, and other hosts do not see it. Each disk is also locked while a VM can write to it, with or without a record.
- The record belongs to this host, which it knows by its `/etc/machine-id`. The record only contains a hash of it. If the machine ID changes, `tivisor` refuses the VM. Create a new record in another directory then, but only if the VM cannot run anywhere else ([how to check it with systemd](systemd.md#if-a-process-is-left)). The new record knows nothing about saved data. If the VM was saved when it ended last, restore it before any `tivisor run`, or what the guest had in its memory is lost. That needs `--ownership-claim rolled-back`, which is only right if the disks are still as they were at the save, or were set back to it.
- Put no other files into the directory, and no directories either. The process may change and delete everything in it while the guest runs, so a guest that takes the process over can do that too.
- Never copy, move or replace the directory while the VM runs, and never use it for two VMs. Do not create a new record because `tivisor` refuses a start: the new one knows nothing about the VM. If you set the whole host back to an earlier moment, the record goes back too, and cannot notice it.
- The host has to support Landlock, because the process writes the record while the guest exists. Without it, `tivisor` refuses to start. With `--isolation off` it starts, but then nothing protects the files of the host from a guest that takes over the process.
- At its end, the process waits up to 5 seconds for I/O of the VM that is not finished, and for others that change the record. If it cannot write that the VM was stopped, a warning says so, and the next `tivisor run` treats the VM as after a power cut. `tivisor restore` then refuses saved data of the VM, **also after a `tivisor save --terminate` that has succeeded.** **Only if a message also says `The disks still fit to`,** and nothing else has used the disks since: copy the disks before anything changes them. The message names the saved data: those that this `tivisor restore` was given, or those of the last save from this process, with their ID. **If it names those that this `tivisor restore` was given, this is only right if the disks were already from their moment when you started it. Then use no others with these disks,** even if `--ownership-claim continues` accepts them: the record can still have newer data as the last ones. **Otherwise, for example if you had forgotten to set the disks back, the data that you gave do not fit.** Those with the ID that a second message shows may fit then. If the message itself names an ID, `tivisor saved show` helps you to find these data: it prints the ID of those in a directory. Look also at the files of a `tivisor save` that has ended with exit code 4 or was stopped: the VM can have finished that save nevertheless. If their names end with `.partial`, first [give them their right names](#saving-a-vm). To restore exactly these data with the copies, `--ownership-claim rolled-back` is right. **With saved data of another moment, also newer ones, it would destroy the file systems of the guest.** **If a later message says that what was said before about saved data and these disks can be wrong, do not follow this sentence any more:** somebody has changed or removed the record in between. **Without this sentence, or after such a message, do not restore the saved data with these disks, and not with copies that you make now either.** Somebody else may have run the VM with the disks, for example if the warning says that the record has changed. Only disks from the moment of the save fit then, such as a snapshot from that moment. Before you start the VM again, make sure that it does not run anywhere else.
- If a VM could not start, or could not be restored and has changed nothing (exit code 1), the record is as before, so you can correct the mistake and use the same command again. If the record could not be set back, a message says that the VM counts as not stopped properly.
- If you end `tivisor run` with a signal before its guest runs, or `tivisor restore` before the first device of the VM continues, the record is as before too. After that, the restored data count as used, even if the guest has not run yet, because a device may have changed a disk. The exit code does not tell which one it was. With `--ownership-claim continues`, you can simply use the same command again, although [these exit codes](#restoring-a-saved-vm) usually forbid it: it refuses if the saved data were used. **Not so with `rolled-back`:** set the disks back again first, or use a new copy from that moment, because the guest may have changed them. **With disks from the moment of a save, whether you have set them back or use a copy, only use the saved data from that moment,** whatever messages appear. If the guest has not run yet, the record can still have newer saved data as the last ones, and accepts them with `--ownership-claim continues`, although they would destroy the file systems of the guest. Mostly, a message of `tivisor run` or `tivisor restore` warns about this and shows their ID, but not if the attempt fails before it reads the record, for example because of a wrong path.
