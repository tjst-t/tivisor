# Running VMs as services of systemd

`examples/systemd/` has units that run each VM as a service of its own, with its own user, and with limits for memory and CPU time. Use them for guests that do not trust each other. For a first look at TiVisor, [try it with Ubuntu](try-ubuntu.md) instead, which needs no installation.

| File | For |
|---|---|
| `tivisor@.service` | Starts the VM `NAME` as `tivisor@NAME` |
| `tivisor-restore@.service` | Continues a [saved VM](#save-and-restore), once |
| `vm.conf` | The settings of one VM for both: arguments, disks, limits |
| `tivisor-vm` | The command that creates, saves, continues and removes these VMs |
| `tivisor-launch@.service`, `tivisor-launch-restore@.service`, `vm-variables.conf` | The same for [a VM that keeps its UEFI variables](#a-vm-that-keeps-its-uefi-variables), which is experimental |

## What this protects

`tivisor` already [restricts itself](running.md#isolation) before the guest runs. The units add what it cannot do alone. Assume that a guest finds a bug and takes over the process of its VM. Then it still cannot:

- **reach other VMs:** each has its own user, so the files and the management API of the others are closed. It cannot see their processes either.
- **change files of the host:** it can only write to the disks of this VM and the directory of its socket. It can read what every user can read, but not `/home` and `/tmp`. There are no capabilities.
- **use other devices** than `/dev/kvm` and those that you add for this VM.
- **use up the memory or the CPUs of the host:** the limits include the threads of TiVisor and the page cache. The VM uses no swap. Make sure that the `MemoryMax=` of all VMs together is less than the memory of the host.

It can do everything with its own VM: read and change its memory and its disks, and use its network interface.

**This does not protect against:**

- the administrator of the host, who can read the memory and the disks of every VM. TiVisor does not support SEV-SNP or TDX, which are made for this.
- guests that learn secrets of others from the time that shared CPU caches and similar parts need. If this matters to you, do not let VMs of different customers share a core, and keep the microcode and the kernel up to date.
- bugs of the kernel of the host, including KVM. Install its updates.
- services of the host that let every user connect to their UNIX socket, for example D-Bus. The units do not close these sockets, so what the user of the VM may do there depends on each service. TiVisor itself does not connect to any of them, and forbids it to itself before the guest runs.
- a guest that uses its disks and its network so much that others become slow. The units have no limits for this.

## Set up a VM

You need systemd 255 or newer, and [a host that can run TiVisor](../README.md#what-you-need). Build TiVisor and the firmware as a normal user. If the script for the firmware needs a package, it shows the command to install it. **With the archive of a release,** only build the firmware, and write `bin/tivisor` instead of `target/release/tivisor` below:

```sh
cargo build --release
scripts/build-firmware.sh
```

Install them. **To install a new version while VMs exist, [read this first](#updating-tivisor).**

```sh
sudo install -m 755 target/release/tivisor /usr/local/bin/tivisor
sudo install -D -m 755 examples/systemd/tivisor-vm /usr/local/sbin/tivisor-vm
sudo install -D -m 644 -t /usr/local/share/tivisor .tmp/firmware/OVMF.fd examples/systemd/vm.conf
sudo install -m 644 examples/systemd/tivisor*@.service /etc/systemd/system/
sudo systemctl daemon-reload
```

If `sudo` does not find `tivisor-vm` later, write `/usr/local/sbin/tivisor-vm`.

**The files of all VMs are in `/var/lib/tivisor`.** If they need a larger file system, mount it there now, before you create the first VM, and with a line in `/etc/fstab`. This page does not describe how to move VMs that exist already, because that is not tested.

Then create a VM from `disk.raw`, a raw disk with a system that starts with UEFI and that you can log in to. `qemu-img convert -O raw IMAGE disk.raw` converts other formats. Most cloud images have no password. They need `qemu-img resize` before the first start, because they are small, and a second disk with your settings for cloud-init. `genisoimage -output seed.iso -volid cidata -joliet -rock user-data meta-data` creates it from two files, which [the documentation of cloud-init](https://cloudinit.readthedocs.io/en/latest/reference/datasources/nocloud.html) describes. After the next command, and also before the first start, install it with `sudo install -o tivisor-vm1 -m 600 seed.iso /var/lib/tivisor/vm1/`, and add `--read-only-disk /var/lib/tivisor/vm1/seed.iso` to `TIVISOR_BOTH` in the settings, after the first disk. Do not leave it in your home directory: the services cannot read `/home`.

```sh
sudo tivisor-vm create vm1 disk.raw
```

This copies the disk, and creates the user `tivisor-vm1`, the directory `/var/lib/tivisor/vm1` and the settings. It never changes a VM that exists already. **`vm1` is the name of the VM on this page: write the name of yours in all commands.** It can have up to 23 lowercase letters and digits. If there is an error:

- **`the VM vm1 is not complete. It has never run`:** correct the reason, [move this VM aside](#remove-a-vm), and create it again.
- **`exists, but not /var/lib/tivisor/vm1/vm`:** the last step of the setup creates this empty file, and the service refuses to start a VM without it. Never create it yourself. If `/var/lib/tivisor` should be on another file system, first make sure that this is mounted: the VM can be complete there. Otherwise, an earlier setup has not finished, and you can move its files aside in the same way.

The settings are in `/etc/systemd/system/tivisor@vm1.service.d/vm.conf`. Change the number of vCPUs, the RAM and the limits there, and run `sudo systemctl daemon-reload` after each change. The [limits](#limits) depend on the RAM and the vCPUs. Both services read this one file, the second one through a link to the file, and refuse to start without it. Do not replace the directory by a link: systemd would not read the settings in it.

Start the VM, and see what it does. If `status` cannot connect yet, try it again after a few seconds:

```sh
sudo systemctl start tivisor@vm1
sudo journalctl --no-pager --namespace=+tivisor-vm1 -u tivisor@vm1
sudo tivisor-vm status vm1
```

If the VM does not run, `status` ends with `No such file or directory`.

To use its serial port, leave with Ctrl+] and then `q`:

```sh
sudo tivisor-vm console vm1
```

`sudo systemctl enable tivisor@vm1` also starts it with the host. If a [saved VM](#save-and-restore) or missing settings prevent this, only the journal says so. `systemctl --failed` does not show it.

**Do not run these services as root.** If root starts `tivisor`, it gives up its privileges, but the files of root stay its own, and there is no other user between two VMs. Also do not run other programs as the user of a VM: they are outside the limits of its service, so a guest that has taken over the process could use them to get around these. `tivisor-vm` runs `tivisor` as this user. That command protects itself against this, but not in the first moment after its start.

**Why the socket has its own directory:** whoever can connect to the management API can do everything with the VM. systemd creates `/run/tivisor/vm1` so that only the user of this VM and root can enter it, and removes it when the process has ended. So no other user can put something at the path before the start, and nothing is left if the process was killed.

### Remove a VM

This deletes nothing. It moves the files and the settings of the VM into a directory such as `/var/lib/tivisor/removed-vm1-20261227-120000`, which only root can enter. [Stop](#stop) the VM first. Write its name instead of `NAME`:

```sh
sudo tivisor-vm remove NAME
```

If it stops with an error, correct the reason and run it again before you create another VM. There can be several such directories then.

This directory has the disk, and everything that was saved. Delete it yourself, when you are sure that nobody needs it any more. Also remove what you have added for this VM, because a new user or a new VM can get the same number or name later:

- its line in `/etc/udev/rules.d/99-tivisor.rules`, and the owner of its block devices
- its network interface, disks in other places, and [copies of its disks](#if-the-record-refuses-a-saved-vm)
- its [journal](#the-output-of-the-guest) with the output of the guest, and the settings for this

## Stop

```sh
sudo systemctl stop tivisor@vm1 tivisor-restore@vm1
```

This names both services, because a [restored](#save-and-restore) VM runs in the second one. It presses the power button of the guest. If the guest has not turned its power off after 30 seconds, TiVisor ends the VM, and the guest loses what it has not flushed to its disks. The same happens when the host shuts down.

- **Wait until the guest has started before you stop the VM or the host.** Until then, the guest may not react to the button. Without a network interface, the start can take longer than you expect, because many guests wait for a network: about 130 seconds in a test with the cloud image of Debian 13.
- **For a guest that needs more than 30 seconds,** add for example `--shutdown-timeout 180` to `TIVISOR_BOTH` in `vm.conf`, and run `sudo systemctl daemon-reload`. This applies from the next start of the VM. If the VM already runs, press the button first and wait: `sudo tivisor-vm power-button vm1`. The service ends when the guest is off.
- **`TimeoutStopSec=` must be at least 60 seconds longer than the time for the guest.** The 240 seconds of the services are enough for up to 180. For more, add a line such as `TimeoutStopSec=660` to the `[Service]` section of `vm.conf`. If it is too short, systemd kills the process, perhaps while it writes to a disk. The guest then loses what it has not flushed, and an [ownership record](#ownership-record) still says that the VM runs.
- **If the storage of the host does not answer, a stop can take several times `TimeoutStopSec=`,** up to about 20 minutes with 240 seconds, because not even systemd can end the process then. A process can then still use the disks after the stop: see [below](#if-a-process-is-left). A shutdown of the host waits for this too. If that is too long for you, you can make `TimeoutStopSec=` shorter in `vm.conf`, within the rule above.
- **When the host turns off or restarts, it waits at most about 30 minutes for everything together.** Then systemd forces it, which ends the VM like a power failure. This is the default of systemd (`JobTimeoutSec=` of `poweroff.target` and `reboot.target`), and was not tested with TiVisor. So a guest cannot use more time than this then, even if `--shutdown-timeout` and `TimeoutStopSec=` are longer. For such a guest, stop the VM before you shut the host down.
- A VM that ends because of a signal (exit codes 130 and 143) is not a failure of the service. All other exit codes except for 0 are, and `systemctl is-failed tivisor@vm1` tells it.
- **The VM never starts again by itself,** except with the host if it is enabled. A restart by the guest stays in the same process. If you change `Restart=` in `tivisor@.service`, a guest that turns its power off must stay off, so do not use `Restart=always`.

### If a process is left

**`failed` or `inactive` does not mean that nothing uses the disks any more.** If the storage of the host does not respond, a process can hang in the kernel, and systemd gives up waiting for it. It can still write to the disks later. `tivisor-vm` changes nothing then, and says so. Before you use the disks of a VM anywhere else, for example on another host, do this **on the host where the VM ran last**:

1. Stop the VM as above, or save it. Then make sure that it does not start again with this host:

   ```sh
   sudo systemctl disable tivisor@vm1 tivisor-launch@vm1
   ```

2. Check whether a process is left:

   ```sh
   sudo ls -d /var/lib/tivisor/vm1 &&
       systemctl show -P ControlGroup tivisor@vm1 tivisor-restore@vm1 \
           tivisor-launch@vm1 tivisor-launch-restore@vm1
   ```

   If this succeeds, and prints only empty lines after the directory, no process is left. **If the directory is not there, you have checked nothing:** the name or the host is wrong, and `systemctl` would print empty lines for that too. If there is another path, a process of the VM is left. Correct the problem of the storage: the process then ends, and the path disappears.
3. Take the disks away from this host, so that nobody can start the VM with them here.

**If a process stays, or if you cannot run these commands, turn the host off before you use the disks anywhere else.** Before it starts again, take the disks away from it: it could start the VM again. That another host starts the VM without an error proves nothing.

## Save and restore

This saves the VM into the directory `/var/lib/tivisor/vm1/saved`, ends it, and waits for that. **While `saved` exists, `tivisor@vm1` refuses to start,** also with the host: it would change the disk, and the saved VM would not match it any more. Do not change the disk yourself either, for example by mounting it, and do not change the disks in `vm.conf`.

```sh
sudo tivisor-vm save vm1
```

This continues the VM where it was saved, and waits until it runs:

```sh
sudo tivisor-vm continue vm1
```

The VM belongs to the service `tivisor-restore@vm1` from then on, until it ends. After that, start it with `tivisor@vm1` as always.

**You can run these commands as often as you want.** If they were interrupted or killed, or if the host has crashed, run the same command again: it does the rest, or tells what to do. Only one of them works on a VM at a time.

`systemctl start tivisor@vm1` then only says `Assertion failed on job for tivisor@vm1.service`. Another reason can be that the VM already runs in the other service. `sudo ls /var/lib/tivisor/vm1` shows whether `saved` or `restored` exists.

**Always use `continue` first when `tivisor@vm1` refuses to start because of `saved` or `restored`.** Start from the disk only if it says so, or to give up the saved VM. The guest then starts as after a power failure: this is safe in every case, and only what it had in its memory is lost. **Once it has started, the saved VM can never continue any more.** Write the name of the VM instead of `NAME`:

```sh
sudo tivisor-vm start-from-disk NAME
```

**Nothing here deletes data.** Data that is not needed any more only gets another name, such as `/var/lib/tivisor/vm1/old-20261227-120000-restored`. It contains everything that the guest had in its memory, also its keys and passwords. Delete it yourself, when the guest works and you do not need it any more: each can be as large as the RAM, and the disks of the guests need this space too. **Never give it its old name,** except after [a save that has failed](#if-a-save-fails): once the guest has run again, its disk has changed, and the old data would destroy its file systems.

### If a save fails

The message tells why, and [this page](save-restore.md#saving-a-vm) what the exit codes mean. **Do not run the commands that `tivisor save` prints,** except for the one below: its files have another name now. See with `sudo tivisor-vm status vm1` whether the VM is still there:

- **It is running or paused:** then it still has everything. Save it again. If the message says that a new save does not correct the problem, or if you do not want to save it any more, let it continue with `sudo tivisor-vm resume vm1`. If it waits for a disk, [do this first](#if-the-host-has-no-space).
- **There is no VM any more:** first see below whether the saved one can continue. If not, run `sudo tivisor-vm start-from-disk vm1`. The guest starts as after a power failure, and the files of the save must never be used after that.

**The saved VM can only continue if it has certainly not run after the save.** One of these has to be true:

- The message says that the VM "has done nothing since the save".
- The message has a command `tivisor terminate` with `--unchanged-since`, and you have run it with `sudo -u tivisor-vm1` in front of it, and it has succeeded. It ends the VM if that is still there. Run it at once, because it only works for a short time after the end of the VM.

Then give the files of this save the name `saved` again, if you have not started the VM since then, and run `continue`. If `continue` finds files with the name `.partial`, it tells more:

```sh
sudo mv -nT /var/lib/tivisor/vm1/old-TIME-saved /var/lib/tivisor/vm1/saved
```

If the command itself was killed, and the VM is still there, save it again too, or let it continue with `resume`. Use `tivisor-vm` for this, not `tivisor`: it also gives the old data in `saved` another name, because they do not match the VM any more once it runs on.

### If the VM does not continue

- **`the guest has not run`, and `saved` is as before:** **if the reason is the ownership record, [read this first](#if-the-record-refuses-a-saved-vm).** Otherwise, correct the reason that the command shows, and run it again. **If you have installed another version of TiVisor since the save, [put the old one back](#updating-tivisor) before you give anything up.** If you cannot correct the reason, for example because a file is damaged, start the VM from its disk.
- **`the guest has perhaps run already`:** start it from its disk. This also happens if you stop the service or the host while the VM starts. If you have interrupted `continue`, run it again before you restart the host: systemd forgets then whether the guest has run.
- **`a save was interrupted`:** there are files with the name `.partial`, which can be the only copy of the memory of the guest. [This page](save-restore.md#saving-a-vm) tells when you can use them, and how to give them their names. Run `continue` again after that. Start from the disk only to give them up.

### Rules

- **Never start or enable `tivisor-restore@` yourself, and do not change its `Restart=no`.** `systemctl restart` turns the VM off and does not start it again. The service first renames `saved` to `restored`, and each service refuses to start while `restored` exists. So the same data is never used twice, also if the host crashes.
- **Do not add `ExecStartPost=`, `ExecStop=` or `ExecStopPost=` to `tivisor-restore@`,** also not through `vm.conf`, which both services use. `restored` only becomes `saved` again if the result of the service proves that the guest has not run: TiVisor has refused to restore the VM (exit codes 1 and 2), or systemd could not start it. An error in such a command looks the same.
- **Do not replace `saved` or `restored` by links.** The services refuse to start then.
- Do not save to a `tmpfs` such as `/dev/shm`. Its content counts for `MemoryMax=` until you delete it, and the host kills the VM during the save.

### Updating TiVisor

[This page](save-restore.md#updating-tivisor) tells which versions can continue a saved VM.

1. **Save or stop all VMs with the old version:** `sudo tivisor-vm save vm1`, or `sudo systemctl stop tivisor@vm1 tivisor-restore@vm1`.
2. **Keep the old version.** You need it if the new one refuses a saved VM:

   ```sh
   old=/usr/local/lib/tivisor-before-update
   sudo mkdir -m 755 $old.part $old.part/bin $old.part/units &&
       sudo cp -p /usr/local/bin/tivisor* $old.part/bin/ &&
       sudo cp -p /usr/local/sbin/tivisor-vm $old.part/ &&
       sudo cp -p /etc/systemd/system/tivisor@.service \
           /etc/systemd/system/tivisor-*@.service $old.part/units/ &&
       sudo sync $old.part/*/* $old.part/* $old.part &&
       sudo mv -T $old.part $old && sudo sync /usr/local/lib &&
       echo "the old version is in $old"
   ```

   **Only go on if the last line is `the old version is in …`.** After any error, correct the reason, and delete what is not complete with `sudo rm -r /usr/local/lib/tivisor-before-update.part`. Then run the commands again. If `mv` says that the directory is not empty, `tivisor-before-update` exists already. **If you have made it during this update, keep it, delete only the `.part`, and go on:** it is the old version. If it is from an earlier update, delete it too, but only if neither a saved nor a running VM needs that version any more.
3. [Install the new files](#set-up-a-vm). **If you have [VMs that keep their UEFI variables](#a-vm-that-keeps-its-uefi-variables), also build and install `tivisor-launch`, `tivisor-variables` and `OVMF-variables.fd` again,** with the commands of that section. Then continue or start the VMs.

   All of these have to come from the same version. If they do not, such a VM usually does not start, and nothing has changed: the message says `Use tivisor and tivisor-variables of the same release`, or that this version of TiVisor `was not tested with the version of EDK II` of the image. As long as these VMs are experimental, do not rely on this check: a difference can also be missed.
4. **If `continue` says that the guest has not run, and you cannot correct the reason, put the old version back.** Do not use `start-from-disk`, which gives the saved VM up:

   ```sh
   old=/usr/local/lib/tivisor-before-update
   sudo install -m 755 $old/bin/* /usr/local/bin/ &&
       sudo install -m 755 $old/tivisor-vm /usr/local/sbin/tivisor-vm &&
       sudo install -m 644 $old/units/* /etc/systemd/system/ &&
       sudo systemctl daemon-reload
   ```

   Then run `continue` again, also for all other VMs that the new version has refused. These commands do not put back `OVMF.fd` and the template `vm.conf` in `/usr/local/share/tivisor`: a saved VM contains its firmware, and existing VMs have their own settings. If the old version refuses the new `OVMF-variables.fd` at a normal start, nothing has changed: start that VM with the new version.

   **As soon as they run, install the new version again.** VMs that the new version runs already go on in the meantime, but the old version may not be able to save them, or to continue what the new one has saved.

   The VMs that you have continued like this still run with the old version, and the new one would refuse them again. **Do not save them while the new version is installed.** Do one of these when you want to stop them next, for example before you restart the host:

   - Shut the guest down, and start the VM with `sudo systemctl start tivisor@vm1`. It uses the new version from then on.
   - To keep what is in its memory, put the old version back first, and save and continue the VM with it.
5. Delete `/usr/local/lib/tivisor-before-update` when neither a saved nor a running VM needs the old version any more. Keep it as long as one runs with the old version, or was saved by it.

## Limits

**Memory:** set `MemoryMax=` to the RAM, plus 1/64 of it, plus 256 MiB. If the process needs more, the kernel kills it, and the guest loses what it has not flushed.

| RAM | `MemoryMax=` |
|---|---|
| 1024 MiB | `1296M` |
| 2048 MiB | `2336M` |
| 8192 MiB | `8576M` |
| 65536 MiB | `66816M` |

The largest VM in the measurements had 16 GiB, so the last value is only calculated. This is enough for 64 vCPUs and 8 disks. Add 0.5 MiB for each vCPU and 10 MiB for each disk above that, 1.25 MiB for each thread above 8 of a disk with `io-threads=N` (70 MiB for a disk with 64), and the size of the kernel and the initramfs if you start them directly and they are larger than 64 MiB together. Most of it is for `tivisor save`, which writes through the page cache: with 64 MiB more than the RAM, the kernel killed a VM of 2 GiB during a save. The numbers come from [measurements](spec/05-isolation/02-design.md#51-systemd-の設定例に入れるもの).

The same values are enough for `--memory-allocation hugetlb-2m` and `hugetlb-1g`, but then `MemoryMax=` does not limit the RAM: by default, [reserved pages](running.md#ram) do not count for it. systemd has no setting for their limits `hugetlb.2MB.max` and `hugetlb.1GB.max`. The example services were not tested with such pages.

**CPU time:** `CPUQuota=` limits the vCPUs together with the threads for disks, the network and the API. With 100% for each vCPU, a guest that uses all its vCPUs and its disks gets a little less than the full vCPUs. A smaller value slows the VM down.

**Disk speed:** TiVisor itself does not limit it, so one guest can use all that the storage of the host can do. systemd can set limits for each device, in `vm.conf`. This example is for 100 MB/s and 1,000 operations per second in each direction:

```
[Service]
IOReadBandwidthMax=/dev/vg0/vm1 100M
IOWriteBandwidthMax=/dev/vg0/vm1 100M
IOReadIOPSMax=/dev/vg0/vm1 1000
IOWriteIOPSMax=/dev/vg0/vm1 1000
```

- **The limit is for a block device, not for a file.** With a file instead of `/dev/vg0/vm1`, it is for the whole disk or volume that has the file system, and all disks of the VM there share it. If the disks of a VM need different limits, give each a block device of its own, for example an LVM volume, and write the lines for each of them. A partition is not enough: its limit is the one of the whole disk.
- **It does nothing if there is no block device on this host,** for example for files on NFS. Set the limit in the storage system then.
- To change it while the VM runs: `sudo systemctl set-property --runtime tivisor@vm1 "IOWriteBandwidthMax=/dev/vg0/vm1 20M"`. After `continue`, the name of the service is `tivisor-restore@vm1`. This ends with the service, so change `vm.conf` too.
- **Do not set it too low.** A save and a restart of the guest wait until the host has finished what it has begun. If that takes more than 30 seconds, the save can fail, and a restart ends the VM (exit code 3). Add the `io-threads` of all disks that share a limit, 8 for each by default. Any guest can then finish in time with these values or more:

  | For every 8 `io-threads` | Least value |
  |---|---|
  | Reads, and writes to a file | 2.5 MB/s |
  | Writes to a block device. The guest can ask for large areas of zeros there, which count in full | 20 MB/s |
  | Operations per second | 100 |

- **Saving counts too,** if the saved data are on the same device. The VM does not run during that time: 10 GiB at 100 MB/s take nearly 2 minutes. Set a higher limit for this time, as above, or use another device for the saved data.
- A large request counts as several operations. `discard` counts as an operation, but not for the bandwidth.

These settings are the `io.max` of cgroup v2, which you can also use without systemd. The user of the VM cannot change them.

**Threads:** `TasksMax=1024` is enough for the largest VM, also with the most `io-threads`. If you have set a smaller limit yourself, compare it with [the number of threads](running.md#threads) that your VM needs. If the limit is too small, the VM does not start, or ends when the guest restarts.

## Other disks, and the network

- **More disk files:** add `--disk` to `TIVISOR_BOTH`, and the path to `ReadWritePaths=`. A file for `--read-only-disk` only has to be readable for the user of the VM. Both services need the same disks in the same order. `--disk-with discard,file=FILE` instead of `--disk FILE` lets the guest give back space with `fstrim`; turn the VM off before you change this, because a saved VM needs the option that it was started with. The option `io-threads=N` makes some disks faster, see [this page](running.md#disks). A saved VM can continue with another number, but it needs more memory, see [the limits](#limits).
- **A block device:** the guest overwrites it, so make sure with `lsblk` that nothing on the host uses it. The user of the VM must own it. Do not add this user to the group `disk`, which can read all disks of the host. Instead, let a rule for udev change the owner of this one device, which it recognizes by its serial number. This is only for a whole disk. Write the name of your VM instead of `NAME`, and your device instead of `/dev/DISK`:

  ```sh
  sudo sh -eu -s -- NAME /dev/DISK <<'END'
  fail() {
      echo "error: $1, so nothing was changed" >&2
      exit 1
  }
  show() {
      udevadm info --query=property "--property=$1" --value "--name=$2"
  }
  rules=/etc/udev/rules.d/99-tivisor.rules
  id "tivisor-$1" >/dev/null || fail "there is no VM $1"
  [ "$(show DEVTYPE "$2")" = disk ] || fail "$2 is not a whole disk"
  serial=$(show ID_SERIAL "$2")
  [ -n "$serial" ] || fail "$2 has no serial number"
  count=0
  for disk in /sys/block/*; do
      [ "$(show ID_SERIAL "${disk##*/}")" != "$serial" ] || count=$((count + 1))
  done
  [ "$count" -eq 1 ] || fail "$count disks have the serial number $serial"
  ! grep -Fqs "ENV{ID_SERIAL}==\"$serial\"" "$rules" || fail "$rules already has a rule for $2"
  echo "SUBSYSTEM==\"block\", ENV{DEVTYPE}==\"disk\", ENV{ID_SERIAL}==\"$serial\", OWNER=\"tivisor-$1\"" >>"$rules"
  udevadm control --reload
  udevadm trigger --settle "$2"
  ls -lL "$2"
  END
  ```

  The last line shows the new owner. If it is not possible for your disk, or for a partition, write the rule yourself, with another property that only this device has. `udevadm info /dev/DISK` shows them. Then add `--disk /dev/disk/by-id/NAME` to `TIVISOR_BOTH`, and `DeviceAllow=/dev/disk/by-id/NAME rw`. `ReadWritePaths=` does not need the device.
- **A network interface:** create the tap for the user of the VM, for example with `ip tuntap add vm1 mode tap user tivisor-vm1 vnet_hdr` and `ip link set vm1 up`. Then add `--nic vm1,MAC` to `TIVISOR_BOTH`, and `DeviceAllow=/dev/net/tun rw`. The units do not create the tap, and one from `ip tuntap` is gone after a restart of the host, together with its [speed limits](running.md#limit-the-speed-of-a-network-interface). If something else creates it at the start of the host, let the VM wait for it, with this at the top of `vm.conf`:

  ```
  [Unit]
  Wants=sys-subsystem-net-devices-vm1.device
  After=sys-subsystem-net-devices-vm1.device
  ```
- **An ownership record:** see [below](#ownership-record).
- **Arguments with spaces** need single quotes: `--cmdline 'console=ttyS0 root=/dev/vda'`. Write `%%` for `%`.

## If the host has no space

If the host cannot write to a disk, the guest gets an I/O error, and most guests then use their file system only for reading. With `--write-errors pause` in `TIVISOR_BOTH`, **TiVisor pauses the VM instead, and the guest notices nothing.** This works from the next start of the VM on, after `sudo systemctl daemon-reload`.

`sudo tivisor-vm status vm1` then shows `disk_error` after `Paused by:`, and also which disk has the problem. The VM does not continue by itself. Correct the reason, for example free some space, and let the disks try the writes again:

```sh
sudo tivisor-vm resume vm1 --retry-disks
```

If the exit code is 3, look at the status again: a write has failed again, or somebody has also paused the VM (`operator`), which only `resume` without the option ends. Until the writes have succeeded, the VM cannot be saved. If the VM ends before that, also with `systemctl stop` or with the host, the guest loses these writes. [This page](running.md#disks) tells more.

## Ownership record

The two services never run the same VM at once, and never use the same saved data twice. An [ownership record](save-restore.md#preventing-that-a-vm-runs-twice) also protects against your own commands, for example `tivisor restore` with a copy of the saved data, if they use the same record. It is optional. If the VM is saved, continue it first. Then stop it, and create the record:

```sh
sudo -u tivisor-vm1 tivisor ownership create /var/lib/tivisor/vm1/ownership
```

In `vm.conf`, remove the `#` before `Environment="TIVISOR_OWNERSHIP=` and `ReadWritePaths=/var/lib/tivisor/%i/ownership`, and run `sudo systemctl daemon-reload`. The commands on this page stay the same. What changes:

- **Always use `sudo tivisor-vm start-from-disk` to give up a saved VM.** `tivisor@vm1` refuses to start without it, also if you have moved `saved` yourself. This command gives the saved VM up in the record too, for this one start. Never write `rolled-back` into `vm.conf`: the record would not protect anything any more.
- After a crash of the host or of TiVisor, `tivisor@vm1` starts with a warning in the journal. A saved VM from before the crash can perhaps not be continued any more, because nobody knows whether it has run after the save. `sudo tivisor-vm continue vm1` tells it. [This page](save-restore.md#preventing-that-a-vm-runs-twice) describes what is still possible.
- Do not change the path of the record, because `start-from-disk` always uses this one. If the host gets another machine ID, both services refuse the VM. If it is saved, [read this first](#if-the-record-refuses-a-saved-vm). Otherwise, [make a new record](#a-new-record).
- **If `/var/lib/tivisor/vm1/ownership/record` is missing later, do not create it again at once.** Check first whether a file system is not mounted, or whether the VM has moved to another host and still runs there. A new record cannot notice that, and two VMs with the same disks destroy them. The conditions are in [a new record](#a-new-record).
- **Do not use the commands and arguments that `tivisor` itself suggests in the output or the journal,** such as `--ownership-claim rolled-back` or a record in another directory. They are for a VM without these services.
- The end of a VM can take 5 seconds longer. The [rule for `TimeoutStopSec=`](#stop) already includes them.
- **Do not let anything continue a saved VM automatically,** also not with a record.

### If the record refuses a saved VM

**If the file `/var/lib/tivisor/vm1/ownership/record` does not exist, do not give the saved VM up, and do not follow the rest of this section.** If you have never created a record, and only the two lines in `vm.conf` are there, write a `#` before them again, run `sudo systemctl daemon-reload`, and continue the VM. Otherwise, its file system is usually not mounted. Mount it, and run `sudo tivisor-vm continue vm1` again. `start-from-disk` refuses too as long as there is no record. If the record is really lost, and you are certain that the VM cannot run on another host, give the saved VM up: create [a new record](#a-new-record), and then use `start-from-disk`. [The general rules](save-restore.md#preventing-that-a-vm-runs-twice) also allow to restore it if the disks are exactly as they were at the save. These services do not offer that, because without the old record nobody can check it, and a mistake destroys the disks. If you give the saved VM up, only what the guest had in its memory is lost.

The record sometimes refuses a saved VM that still fits to its disks. It can then continue once without the record. **But nothing protects it then: if a disk is not exactly as it was after the save, the guest destroys its file systems.** Only do this if one of the two cases below is true, and everything that both need. In every other case, or if you are not sure, give the saved VM up with `start-from-disk`. To give it up after the machine ID has changed, first create [a new record](#a-new-record), which `continue` does not accept. **If the VM may run on another host, do neither before you have made sure that it does not.**

**First copy all disks that the VM can write to.** Only this helps if you are wrong. The copies need a directory that only root can open. This copies `disk.raw`: in the second command, add the paths of the other disks after it. If two have the same name, copy the second one with a `cp` line of its own to another name, and note its path. If `df -h /var/lib/tivisor` does not show enough space, use a directory on another file system: a full one also stops your other VMs. You can go on without copies if there is no space at all, but then a mistake destroys the disks for good.

```sh
sudo mkdir -m 700 /var/lib/tivisor/copies-vm1.part &&
    sudo cp -P --sparse=always /var/lib/tivisor/vm1/disk.raw /var/lib/tivisor/copies-vm1.part/ &&
    sudo find /var/lib/tivisor/copies-vm1.part -type l -ls -exec false {} + &&
    sudo sync -f /var/lib/tivisor/copies-vm1.part &&
    sudo mv --backup=numbered -T /var/lib/tivisor/copies-vm1.part /var/lib/tivisor/copies-vm1 &&
    sudo sync /var/lib/tivisor
```

The copies are complete when `copies-vm1.part` has become `copies-vm1`. After an error or an interruption, make sure that `cp` has ended, delete `copies-vm1.part`, and begin again. If `cp` does not go on, look at each disk with `ls -l` in another terminal: the line of a normal file begins with `-`. If one of the disk files is something else, for example a pipe with `p`, do not use it: a guest that has taken over `tivisor` can have replaced it. If there was a `copies-vm1` from an earlier time, it is `copies-vm1.~1~` afterwards, or `.~2~` and so on. Do not use it. Do not copy again after the VM has run, because those copies can already be damaged.

If a disk is a link, this stops and shows where the link leads. A guest that has taken over `tivisor` can make one to a secret file of the host. Only if you have made the link yourself, and it leads to a normal file, begin again with the path that `realpath` shows for it. The copy then belongs to that path, also when you put it back.

**For a block device, never note or use a name like `/dev/sdb`:** after a restart of the host, it can belong to the disk of another VM or of the host. Use its path in `/dev/disk/by-id`, and do not add it to the second command, but write a line of its own after that: `sudo cp -L --sparse=always /dev/disk/by-id/NAME /var/lib/tivisor/copies-vm1.part/NAME &&`. The copy then has the name of the device. If the VM has only block devices, such lines replace the second command.

Then look at what has happened since the save:

```sh
sudo find -H /var/lib/tivisor/vm1/disk.raw -newer /var/lib/tivisor/vm1/saved/state
sudo journalctl --no-pager --merge --namespace=+tivisor-vm1 -u tivisor@vm1 -u tivisor-restore@vm1 --since "@$(sudo stat -c %Y /var/lib/tivisor/vm1/saved/state)"
```

If the VM has [a journal of its own](#the-output-of-the-guest), the messages of `tivisor` are only there. Check that it goes back far enough: `sudo journalctl --no-pager --merge --namespace=tivisor-vm1` has to show something from just before the save. The guest can imitate messages in this journal.

**Case 1: the record could not be written after the save.** All of this is true:

- `sudo tivisor-vm continue vm1` shows `the VM was not stopped properly after its last start`.
- The journal has exactly one `warning: --ownership`, and after it `The disks still fit to the saved data with the ID`. `sudo tivisor saved show /var/lib/tivisor/vm1/saved` prints the same ID after `Saved VM:`. A second warning, for example from a restore that has failed, or because somebody has changed the record, means that this is not case 1.

**Case 2: the host has got another machine ID after the save.** All of this is true:

- `sudo tivisor-vm continue vm1` shows `the ownership record says that the VM belongs to another host. It also says this if the machine ID of this host has changed`.
- You know when and why the machine ID has changed.
- The journal has `Deactivated successfully`, which is the end of the save, and no `warning: --ownership`.

**Both cases also need all of this:**

- The first command, `find`, shows nothing, also no error. If it shows a disk, something has changed it. Add the other disk files that the VM can write to. **This alone does not prove anything:** it does not notice an older copy of a disk, a clock that was set back, or a change of a block device.
- You have seen that the `sudo tivisor-vm save vm1` which made this data ended with `is saved, and its service has ended`. **`is saved already` does not prove this:** another `save` also shows that if the first one was interrupted and the VM ran on.
- Since then, nobody has renamed or replaced `saved` or a disk, or restored them or the whole host from a backup or a snapshot. This is not a copy of the host.
- Since then, nothing has used the disks: not this VM, no other host, no other command of `tivisor`, and no `mount`. If other hosts can reach the disks, look there.

Then:

1. Write a `#` before the two lines for the record in `vm.conf`, and run `sudo systemctl daemon-reload`.
2. Put the old record aside with the `mv` command [below](#a-new-record), and check that `ownership` does not exist any more. Do not create a new one yet: it would refuse the saved VM.
3. Run `sudo tivisor-vm continue vm1`. If this fails too, the record was not the only reason, and [the usual rules](#if-the-vm-does-not-continue) apply. Before you try it again, check the last list again, because no record does that now.

**The VM has no record now, whatever the result is.** `tivisor-vm` reminds you of this after each success, and with `status`. When the VM is stopped the next time, and not saved, create a new record as [above](#ownership-record). Also do this if you have given the saved VM up.

If the guest finds errors in its file systems, [stop it](#stop), and replace **all** disks by the copies from before. Check with `sudo ls -l --time-style=full-iso /var/lib/tivisor/copies-vm1` that you made them this time: older ones do not have the last data of the guest. Do this for each disk file, with its name everywhere instead of `disk.raw`. It needs the space for another copy, because the old file stays as `disk.raw.~1~`. If there is not enough, first move the old file to another file system, into a directory that you make there with `sudo mkdir -m 700`:

```sh
sudo cp -T --sparse=always --remove-destination /var/lib/tivisor/copies-vm1/disk.raw /var/lib/tivisor/vm1/disk.raw.part &&
    sudo chown -h tivisor-vm1: /var/lib/tivisor/vm1/disk.raw.part &&
    sudo sync /var/lib/tivisor/vm1/disk.raw.part &&
    sudo mv --backup=numbered -T /var/lib/tivisor/vm1/disk.raw.part /var/lib/tivisor/vm1/disk.raw &&
    sudo sync /var/lib/tivisor/vm1
```

For a block device, use `sudo dd if=/var/lib/tivisor/copies-vm1/NAME of=/dev/disk/by-id/NAME bs=4M conv=nocreat,fsync` instead, twice with the same `NAME`. After an error, correct the reason and repeat it for this disk. **But if the VM can have started before all disks were replaced, for example after a restart of the host, stop it and replace all of them again.** With old and new disks together, it damages all of them, but not the copies. When this has worked for all disks, run `sudo tivisor-vm start-from-disk vm1`.

Whether the VM has continued, or has started from its disks or from the copies: when you have made sure that it works correctly, delete `copies-vm1`, the old disks like `disk.raw.~1~` and those that you have moved, and older copies like `copies-vm1.~1~`.

### A new record

Only do this if the VM is stopped and cannot run on any other host ([how to check it](#if-a-process-is-left)). A new record knows nothing about a saved VM, so `continue` refuses that afterwards. Put the old record aside:

```sh
sudo mv -nT /var/lib/tivisor/vm1/ownership /var/lib/tivisor/vm1/old-ownership
```

If `ownership` still exists after this, there was an older `old-ownership`: use another name for this one that also begins with `old-ownership`, for example `old-ownership-2`. Then create the record as [above](#ownership-record), with the two lines in `vm.conf` and `daemon-reload`.

## A VM that keeps its UEFI variables

**This is experimental**, and its settings can change in any version. The VMs above forget the [UEFI variables](uefi-variables.md), such as the boot order that the guest has set, when their process ends. A VM of `tivisor-launch@.service` keeps them. What is missing:

- **There are no steps yet for the keys of Secure Boot**, so it does not protect the VM.
- The programs are not in the archive of a release. Build them from the source.
- **A saved VM cannot continue with older disks,** and not after its variables or its ownership record are lost: [the VM then starts from its disks](#go-back-to-a-backup-or-replace-a-lost-record), without what was in its memory.
- A VM of `tivisor@.service` cannot become one of these. Create a new one from its disk.

Set up everything [as above](#set-up-a-vm) first. Then build the firmware that keeps variables, and install the other programs, as a normal user in the directory of the source:

```sh
scripts/build-firmware.sh variables
sudo install -m 755 target/release/tivisor-launch target/release/tivisor-variables /usr/local/bin/
sudo install -D -m 644 -t /usr/local/share/tivisor .tmp/firmware/OVMF-variables.fd \
    .tmp/firmware/OVMF-variables.fd.info examples/systemd/vm-variables.conf
```

Create a VM, and start it. The names of these VMs and those above must be different:

```sh
sudo tivisor-vm create vm1 disk.raw --variables
sudo systemctl start tivisor-launch@vm1
sudo tivisor-vm status vm1
```

**All commands of `tivisor-vm` are the same.** They find out by the settings which kind of VM it is. For everything else on this page, use the names in the right column:

| Above | A VM that keeps its variables |
|---|---|
| `tivisor@vm1` | `tivisor-launch@vm1` |
| `tivisor-restore@vm1` | `tivisor-launch-restore@vm1` |
| `/etc/systemd/system/tivisor@vm1.service.d/vm.conf` | `/etc/systemd/system/tivisor-launch@vm1.service.d/vm.conf` |
| `/var/lib/tivisor/vm1/disk.raw` | `/var/lib/tivisor/vm1/disks/disk.raw` |
| `MemoryMax=`: RAM, 1/64 of it, and 256 MiB | The same, and 64 MiB more for the process that keeps the variables: `2400M` for 2048 MiB |
| `sudo -u tivisor-vm1 tivisor …`, for commands with `--api` | `sudo -u tiop-vm1 tivisor …` |
| `TimeoutStopSec=240` | `TimeoutStopSec=300`. The rule for longer times is the same, but add 60 seconds more |

```sh
sudo systemctl stop tivisor-launch@vm1 tivisor-launch-restore@vm1
```

What is different:

- **Three users for each VM:** `tivisor-vm1` for TiVisor, `tivars-vm1` for the process that keeps the variables, and `tiop-vm1` for the commands that control the VM. So a guest that has taken over TiVisor cannot read or write the files with the variables or a saved VM. **Nothing else may run as one of these users,** and none of their numbers may be used elsewhere, also not in a container: the VM does not start as long as there is such a process.
- **The service starts as root.** `tivisor-launch` needs that to change to the users, and becomes TiVisor in the first seconds. [This page](launcher.md) explains what it does. After that, nothing in the service is root, or has a privilege. A list of the service (`CapabilityBoundingSet=`) still names three, but no process can get them.
- **The ownership record is always there**, in `/var/lib/tivisor/vm1/ownership`. Do not add `TIVISOR_OWNERSHIP`, and never write `TIVISOR_CLAIM` or `--ownership-claim` into `vm.conf`: the record would not protect the VM any more. The steps for [a new record](#a-new-record) are not for these VMs, which have [their own](#the-ownership-record-is-lost).
- **If the process that keeps the variables ends, the guest stops, as after a power failure.** TiVisor then waits 10 minutes, and [you can start the guest again with `tivisor reset`](#if-the-process-with-the-variables-fails). After that, the service has failed with exit code 3. Nothing starts the guest again by itself.
- **`continue` can be tried again, also if the guest has perhaps run.** The record decides it: if the guest has run with the saved data, TiVisor refuses them, and nothing changes. Then use `start-from-disk`. Do not let anything run `continue` automatically.
- **`save` fails if there is a saved VM already.** It cannot tell whether the guest has run with it since the save. `continue` finds that out.
- **`start-from-disk` does not accept an older copy of the variables,** and changes nothing then: a saved VM keeps its name. Until the VM runs, this name is `discarding-saved` or `discarding-restored`. If you see it later, the command was interrupted, for example with Ctrl+C or because the host has crashed. No service starts the VM then. Run `start-from-disk` again to give the saved VM up, or `continue` to keep it: if the guest has already run from its disk, the record refuses the saved VM.
- **Always use `tivisor-vm` after a failure.** It refuses to go on as long as a process of the last start is left. `systemctl start` also refuses that, but then systemd kills what is left, before you can see it.
- **A start while the VM is ending waits for its end,** also after the guest has turned its power off itself. There is one exception: while a VM that was restored is ending, `systemctl start tivisor-launch@vm1` can say `Assertion failed`. Nothing has changed then. Run it again when the VM has ended.
- **A network interface** needs all of these lines in `vm.conf`. The first one replaces the one with `TIVISOR_BOTH`. `lan` is only a name that connects them, `vm1` is [the tap](#other-disks-and-the-network), and `MAC` its address in the guest:

  ```
  Environment="TIVISOR_BOTH=--disk /var/lib/tivisor/%i/disks/disk.raw --nic-with mac=MAC,mtu=@lan,fd=@lan"
  Environment="TIVISOR_DEVICES=--tap lan=vm1"
  DeviceAllow=/dev/net/tun rw
  ```

- **A block device** works as [above](#other-disks-and-the-network), with `DeviceAllow=`. Another disk file belongs in `/var/lib/tivisor/vm1/disks`, or needs a line with `ReadWritePaths=`.
- **If a line is missing**, TiVisor or `tivisor-launch` says so in the journal, and nothing has changed. `cannot open … Operation not permitted` means that `DeviceAllow=` is missing, and `Read-only file system` that `ReadWritePaths=` is.

### If the process with the variables fails

The guest stops at once, and loses what it has not written to its disks. Every change of a variable that it was told to be stored is still there. TiVisor waits 10 minutes for you, with the disks locked. The same is true for other failures in which TiVisor itself goes on. These steps are for both services:

1. Look at the VM with `sudo tivisor-vm status vm1`. They help if it shows `State: failed`, and, if the variables have failed, also `but a reset can start their process again`. The reason is in the same line.
2. Start the guest again:

   ```sh
   sudo -u tiop-vm1 tivisor reset --api /run/tivisor/vm1/api
   ```

   This only asks for it. Look at the status again: `State: running` and `UEFI variables: active` mean that it has worked. It can take more than a minute if something does not answer.
3. If the VM has ended, for example because the reset has failed or the 10 minutes are over, the service has failed with exit code 3. This code alone does not tell whether the guest has run. So first run `sudo tivisor-vm continue vm1`, which cannot do any harm here:

   - If the guest has not run since a save, this continues the saved VM, and nothing is lost.
   - If it says `there is no complete saved VM`, or `the ownership record says that these saved data do not have the last state of the VM`, run `sudo tivisor-vm start-from-disk vm1`. After the second message, the guest has run with the saved data, or perhaps has, so nothing can use them again.
   - After any other message, follow that one first, and [the next section](#if-such-a-vm-does-not-start-or-continue). `start-from-disk` would give up a saved VM that can perhaps still continue.

- **The service only fails after the 10 minutes.** If `OnFailure=` or a monitoring of failed services should tell you sooner, set `Environment=TIVISOR_FAILURE_TIMEOUT=0` in `vm.conf`. The VM then ends at once, and only step 3 is possible. Or keep the time, and watch the VM with `tivisor status` or `tivisor events`.
- The value is a whole number of seconds, up to 604800 (7 days). With anything else, the VM does not start, and nothing changes. Run `sudo systemctl daemon-reload` after a change. It applies from the next start of the VM. **If `vm.conf` already has `--failure-timeout` in `TIVISOR_RUN` or `TIVISOR_BOTH`, remove it and use `TIVISOR_FAILURE_TIMEOUT` instead:** the services pass this argument themselves now, so the VM does not start with it (`given twice`).
- `systemctl stop` ends the wait at once.
- The process can be started again up to 100 times until the VM ends. The warning `no other process can be started for the UEFI variables any more` in the journal (with `tivisor events`, the event `uefi_variables_not_renewable`) says that it is not possible any more, for example because the process that starts it has ended. The VM goes on, but ends at the next failure.
- **If the kernel has killed the process because there was not enough memory,** systemd ends the whole service by default (`OOMPolicy=stop`, not tested here), so only step 3 is possible. `MemoryMax=` is then probably too small.

### If such a VM does not start or continue

Read the messages in the journal first: `sudo journalctl -u tivisor-launch@vm1 -u tivisor-launch-restore@vm1`. After `the guest has not run`, everything is as before.

**If the message is about the ownership record, the UEFI variables or the store,** the parts of the VM do not fit to each other. Do not copy anything back before you know which one is wrong. Go through [If TiVisor refuses to start a VM](uefi-variables.md#if-tivisor-refuses-to-start-a-vm), which finds that out. The parts are in `/var/lib/tivisor/vm1`: the disks in `disks`, the store in `variables`, the record in `ownership`, and the saved VM in `saved`. Where that page starts or restores the VM with its own commands, use these instead:

| That page says | Here |
|---|---|
| Use the right store or the right record | Mount its file system, or give the right directory the name `variables` or `ownership`. Its [owner](uefi-variables.md#if-the-owner-or-the-permissions-of-the-store-are-wrong) must stay `tivars-vm1`, or `tivisor-vm1` for the record |
| `tivisor run` with `continues` | `sudo systemctl start tivisor-launch@vm1` |
| `tivisor restore` with `continues` | `sudo tivisor-vm continue vm1` |
| `tivisor run` with `discards-saved`, also **after you have set the disks back to an earlier moment** | `sudo tivisor-vm start-from-disk vm1`. For older disks, first follow [the steps below](#go-back-to-a-backup-or-replace-a-lost-record): otherwise `continue` could still use the saved VM with them |
| `tivisor run` with `rolled-back`, for an older copy of the store | [The steps below](#only-an-older-copy-of-the-variables-is-left). `start-from-disk` never accepts an older copy by itself |
| `tivisor restore` with `rolled-back` or `--new-store` | **Not possible with these services.** They would have to believe that all disks are from the moment of the save, and a mistake destroys the file systems of the guest. Start the VM from its disks |
| `tivisor ownership show …` and `set-variables …` | With `sudo -u tivisor-vm1` in front of it, and `/var/lib/tivisor/vm1/ownership` as `DIR` |
| `tivisor ownership create …`, for a new record | [The steps below](#the-ownership-record-is-lost) |
| Give the VM a new store | See below |
| `tivisor saved show …` | With `sudo -u tiop-vm1` in front of it |

**For a new store,** first read [the conditions](uefi-variables.md#give-the-vm-a-new-store): all UEFI variables are lost, and a saved VM too. If there is still something with the name `variables`, give it another name with `sudo mv -nT /var/lib/tivisor/vm1/variables /var/lib/tivisor/vm1/old-variables`. Then create the store. The first command makes its directory, because its user cannot do that:

```sh
sudo install -d -m 0700 -o tivars-vm1 -g tivars-vm1 /var/lib/tivisor/vm1/variables &&
    sudo sync /var/lib/tivisor/vm1 &&
    sudo -u tivars-vm1 tivisor-variables create /var/lib/tivisor/vm1/variables --template none
```

The last line of the output is the generation. Write it instead of `GENERATION` below, and what the line `Revision` of the next command shows instead of `REVISION`:

```sh
sudo -u tivisor-vm1 tivisor ownership show /var/lib/tivisor/vm1/ownership
```

```sh
sudo -u tivisor-vm1 tivisor ownership set-variables /var/lib/tivisor/vm1/ownership --revision REVISION --to GENERATION
```

If the disks are the newest ones, `sudo systemctl start tivisor-launch@vm1` starts the VM.

**If the VM is saved,** `set-variables` and `systemctl start` refuse. The saved data contain the UEFI variables too, so perhaps you do not need a new store. **First make sure that you can give up what was in the memory of the guest:** the saved VM can never continue after this. Then add `--discard-saved` at the end of the command with `set-variables`, and start the VM with `sudo tivisor-vm start-from-disk vm1` instead.

### Go back to a backup, or replace a lost record

These are the steps if you set the disks back to an earlier moment, for example with a backup, if only an older copy of the variables is left, or if the ownership record is lost. The VM then always starts from its disks, as after a power failure. **What the guest had in its memory at a save is lost,** and saved data from before can never be used again.

**Always do these two things first,** before you change anything:

1. Stop the VM, disable its service, and make sure that no process is left: steps 1 and 2 of [If a process is left](#if-a-process-is-left). Without `disable`, the VM could start with the host while only a part of it is replaced.
2. Put the saved data aside, whatever their name is. **Otherwise, `continue` could still use them with the older disks, and destroy the file systems of the guest.** TiVisor does not always notice that. If there are none, this changes nothing, and you can run it again after an interruption:

   ```sh
   sudo mkdir -p -m 700 /var/lib/tivisor/vm1/old-saved &&
       sudo find /var/lib/tivisor/vm1 -mindepth 1 -maxdepth 1 \( -name saved -o -name restored -o -name 'discarding-*' \) \
           -exec mv -v --backup=numbered -t /var/lib/tivisor/vm1/old-saved {} + &&
       sudo sync /var/lib/tivisor/vm1
   ```

   If you change your mind before you have replaced a disk, `mv` gives them their names again. After that, never.

Then do what applies of the three parts below. **If more than one does, first replace everything, and only then run `start-from-disk` for the first time.** It gives the VM a new VM Generation ID, so that the guest can notice that its disks are older, which [does not help every guest](running.md#identity-of-the-vm). This only counts for this one start.

**Until `start-from-disk` has succeeded, never use `systemctl start`. TiVisor does not refuse this if the VM was not saved,** and the guest then runs with the ID that it had before.

When the VM works, enable the service again if it was enabled, and delete `old-saved` and the old disks.

#### Set the disks back

**First do [the two things above](#go-back-to-a-backup-or-replace-a-lost-record):** stop and disable the VM, and put the saved data aside.

**Leave the variables and the ownership record as they are, also if your backup has older ones.** They have the last keys. This replaces `disk.raw` by the file `BACKUP`. It keeps the old disk as `disk.raw.~1~`, so it needs the space for both:

```sh
sudo install -m 600 /dev/null /var/lib/tivisor/vm1/disk.raw.new &&
    sudo cp --sparse=always BACKUP /var/lib/tivisor/vm1/disk.raw.new &&
    sudo chown tivisor-vm1: /var/lib/tivisor/vm1/disk.raw.new &&
    sudo sync /var/lib/tivisor/vm1/disk.raw.new &&
    sudo mv --backup=numbered -T /var/lib/tivisor/vm1/disk.raw.new /var/lib/tivisor/vm1/disks/disk.raw &&
    sudo sync /var/lib/tivisor/vm1/disks
```

Do this for **all** disks that the VM can write to, with copies from the same moment, and with the name of each disk everywhere instead of `disk.raw`. For a block device, use the `dd` command of [this section](#if-the-record-refuses-a-saved-vm). After an error, correct the reason, and repeat it for this disk. **If the VM can have started before all disks were replaced, stop it, and replace all of them again.** With old and new disks together, it damages all of them.

Then run `sudo tivisor-vm start-from-disk vm1`, **and not `systemctl start`, which TiVisor does not refuse if the VM was not saved.** If `start-from-disk` refuses, correct the reason, and use this command again.

If you have used `systemctl start` by mistake, stop the VM. If all disks had been replaced before that, they still belong together, and you do not have to replace them again. Otherwise, replace all of them again, as above. Then run `start-from-disk`. This does not undo what the guest has done meanwhile: other systems can have seen identifiers and numbers that it has used for the second time.

#### Only an older copy of the variables is left

**First do [the two things above](#go-back-to-a-backup-or-replace-a-lost-record):** stop and disable the VM, and put the saved data aside.

Read [what you lose with an older copy](uefi-variables.md#start-from-the-disks) first. Then use the newest copy that you have, and only one that nobody but root can have changed. **Saved data contain the UEFI variables too, and can have newer keys than your copies.** These services cannot get them out. So do not delete `old-saved` if the VM was saved after the copy was made and you need the keys. If there is still something with the name `variables`, give it another name as for a new store above. This puts the directory `COPY` in its place:

```sh
sudo install -d -m 0700 /var/lib/tivisor/vm1/variables.new &&
    sudo cp -RPT --no-preserve=mode,ownership COPY /var/lib/tivisor/vm1/variables.new &&
    sudo chown -hR tivars-vm1: /var/lib/tivisor/vm1/variables.new &&
    sudo sync -f /var/lib/tivisor/vm1 &&
    sudo mv -T /var/lib/tivisor/vm1/variables.new /var/lib/tivisor/vm1/variables &&
    sudo sync /var/lib/tivisor/vm1
```

After an error or an interruption, delete `variables.new`, and begin again.

Now run `sudo tivisor-vm start-from-disk vm1`. **It refuses the older copy, and shows what you have to compare.** The numbers are shortened here:

```
the UEFI variables in the store are older than those of the ownership record
ownership record: variables d2a4…d8d8:0000000000000001-0000000000000009:0182…50de; the VM was stopped; no saved data
store: variables d2a4…d8d8:0000000000000001-0000000000000005:01c7…9a41
```

- **The first 32 digits must be the same in both lines.** If they are not, this store belongs to another VM, or was replaced by a new one later: do not use it.
- **The numbers after them, up to the next colon, tell which one is newer.** They are hexadecimal: the digits `a` to `f` are larger than `9`. Here, the record knows the change 9, and the copy only has the 5. If you have several copies, use the one with the largest number.
- If it says something else than `are older than`, or if the line `store:` also has `not used yet:`, go through [If TiVisor refuses to start a VM](uefi-variables.md#if-tivisor-refuses-to-start-a-vm) first.

If you are sure, tell the record that the next start uses this copy: use the command with `set-variables` [above](#if-such-a-vm-does-not-start-or-continue), with everything after `store: variables ` as `GENERATION`, and the line `Revision` of the command before it. Add `--discard-saved` if it refuses because of a saved VM. Then run `sudo tivisor-vm start-from-disk vm1` again. **After that, delete the other copies of this store, or keep them where nothing starts a VM.** TiVisor cannot always tell them apart from the one that you have chosen.

#### The ownership record is lost

**First do [the two things above](#go-back-to-a-backup-or-replace-a-lost-record):** stop and disable the VM, and put the saved data aside.

**Two VMs with the same disks destroy them, and only the record prevents that.** So first make sure that it is really lost, and not only its file system that is not mounted. Then make sure that no other host that has ever run this VM can start it again. It is not enough that you cannot reach a host: turn it off, or take the disks away from it. If you have an older copy of the record, do not use it, but keep it to compare.

If there is still something with the name `ownership`, give it another name that begins with `old-ownership`, with the `mv` command of [A new record](#a-new-record). Then create a new record. **If the output has an error, do not go on:**

```sh
sudo tivisor ownership create /var/lib/tivisor/vm1/ownership.new &&
    sudo chown -R tivisor-vm1: /var/lib/tivisor/vm1/ownership.new &&
    sudo sync -f /var/lib/tivisor/vm1 &&
    sudo mv -T /var/lib/tivisor/vm1/ownership.new /var/lib/tivisor/vm1/ownership &&
    sudo sync /var/lib/tivisor/vm1
```

After an error or an interruption, delete `ownership.new`, and begin again.

Now run `sudo tivisor-vm start-from-disk vm1`. **It refuses, because the new record knows no variables, and shows those of the store:**

```
it is not certain which UEFI variables are right
ownership record: no variables; the VM was stopped; no saved data
store: variables d2a4…d8d8:0000000000000001-0000000000000009:0182…50de
```

Compare them with an older copy of the record, if you have one. `sudo tivisor ownership show DIR` shows it, with its directory as `DIR`:

```
Revision:       95e6041d6f61f6d4ee766522375c3405
Usage:          stopped
Host:           this
Owner number:   1
Last saved VM:  none
Variables:      d2a4…d8d8:0000000000000001-0000000000000007:01f3…6c12
```

- **The first 32 digits after `store: variables` and after `Variables:` must be the same.** Otherwise, it is the wrong store, or the wrong copy.
- **The store must have the same number (hexadecimal, as above), or a larger one,** like here the 9 and the 7. A smaller one means that this store is an older copy: look for a newer one.
- **If the number is the same, all digits after the last colon must be the same too.** If they are not, the store was copied and both copies were used: stop here, and take the last line of [the table](uefi-variables.md#3-do-what-applies). TiVisor cannot warn you, because the new record knows no variables.
- If the line `store:` also has `not used yet:`, go through [If TiVisor refuses to start a VM](uefi-variables.md#if-tivisor-refuses-to-start-a-vm) first.
- Without an older copy of the record, you have to know yourself that the store is the last one of this VM.
- Do not use `Last saved VM` of the older copy for anything: the VM can have run since then.

Then use the commands with `ownership show` and `set-variables` [above](#if-such-a-vm-does-not-start-or-continue), with everything after `store: variables ` as `GENERATION`, and run `sudo tivisor-vm start-from-disk vm1` again.

### If saved data have two names

The message `there are both … and …` means that somebody has given saved data one of these names by hand, for example `saved` next to `discarding-saved`. **TiVisor cannot know which of them fits to the disk, so do not delete any of them.** These commands print the ID of each after `Saved VM:`. If the message shows `restored`, write that instead of `saved`:

```sh
sudo -u tiop-vm1 tivisor saved show /var/lib/tivisor/vm1/saved
sudo -u tiop-vm1 tivisor saved show /var/lib/tivisor/vm1/discarding-saved
```

Compare them with `Last saved VM` in the output of `sudo -u tivisor-vm1 tivisor ownership show /var/lib/tivisor/vm1/ownership`:

- **One of them has the same ID:** only this one can perhaps continue. Give the other one a name like those that `tivisor-vm` gives, for example with `sudo mv -nT /var/lib/tivisor/vm1/discarding-saved /var/lib/tivisor/vm1/old-20270101-120000-saved`. Then run `sudo tivisor-vm continue vm1`.
- **The record says `none`:** the VM has run since then, so neither can continue. Give both such a name, each with another time. Then `sudo systemctl start tivisor-launch@vm1` starts the VM from its disk.
- **The record has another ID:** other saved data have the last state of the VM. Look for them before you do anything else.

## The output of the guest

The units discard what the guest prints at its serial port, because it could fill the journal of the host. `tivisor console` shows it from the moment you connect. To keep it, give the VM a journal of its own, with limits of its own, for example `SystemMaxUse=` in `/etc/systemd/journald@tivisor-vm1.conf` ([journald.conf](https://www.freedesktop.org/software/systemd/man/latest/journald.conf.html)). In `vm.conf`:

```
StandardOutput=journal
LogNamespace=tivisor-%i
```

`sudo journalctl --namespace=tivisor-vm1` then shows the output, and also the messages of TiVisor, which are not in the normal journal any more. The messages of systemd about the service stay in the normal journal. `tivisor-vm` shows both, and so does `--namespace=+tivisor-vm1`. The guest can print any text, also one that looks like a message of TiVisor.

## What was tested

`scripts/systemd-tests.sh` uses the units as services of the system, in a VM with Debian 13 (systemd 257, Linux 6.12), and does not change your host. It tests:

- the blocks of commands on this page, as a normal user with `sudo`, except for the build and the console
- what a process with these settings can open, read and write
- start, reset, stop, a killed process, too little memory, the limits for CPU time and threads, and five saves with all of the RAM in use
- a guest that needs 100 seconds to turn its power off, with `--shutdown-timeout 180`
- a saved VM when the host restarts, a crash of the host at the start of a restore, failed restores, and a restored VM that is killed
- `tivisor-vm` twice, at once, killed, or at the wrong time: for example, to continue a VM that runs, whose restore has failed, or that was saved again while the old data was still there
- a service that has failed while a process of its VM is left
- links instead of the saved data, and `/var/lib/tivisor` on a file system that is not mounted later
- an ownership record: save, continue, a second restore of the same data, a start after a crash of the host, a saved VM that is given up, and one that continues without the record, because this could not be written or the host has got another machine ID, with a copy of the disk before
- a VM that waits because the file system of its disk is full
- a block device, with its copy and the way back, a network interface, and a journal for each VM, also for a restore that fails

`cargo test` runs `tivisor-vm` with programs that only imitate systemd and `tivisor`. It kills it before and after each step, and tries it in all states of the VM and its data.

**A VM that keeps its UEFI variables** has its own tests in the same script, and `cargo test` uses the same tests of `tivisor-vm` for both kinds:

- the commands of [its section](#a-vm-that-keeps-its-uefi-variables), users, files and privileges, and that a variable is still there after a new start and in a VM that continues
- starting it again at once, several times: after `restart`, after the guest has turned its power off, after TiVisor, the processes with the variables, or all of them were killed
- [a process with the variables that fails](#if-the-process-with-the-variables-fails), in both services: the reset, each command of `tivisor-vm` and `systemctl stop` while the VM waits, a stop during the reset, the end of the wait (with 5 seconds), and wrong values for the time
- a save, a restore, a start from the disk, and an older copy of the store, which is refused
- each condition of the two services alone, a new store, and an image of the firmware for another version
- a start from the disk that was interrupted, or killed after the guest has run: no command uses the old saved data after that
- a restore that fails before TiVisor starts, while the variables are loaded, or because of a signal: no process is left, and nothing else starts the VM meanwhile
- a guest that has run after a restore, and then TiVisor or the other process is killed, or the host has a power failure: `continue` refuses, and the disk, the variables and the saved data stay the same
- [going back to a backup](#go-back-to-a-backup-or-replace-a-lost-record): older disks, an older copy of the variables, and a lost record, one after the other. Each time, the first start has a new VM Generation ID, and the one after a crash is a usual start again
- a service that has failed while a process of any of the three users is left

Not tested for these VMs: going back with several disks or with more than one of the three parts at once, block devices, a storage of the host that does not answer, and a VM that starts or ends together with the host.

On Ubuntu 24.04 (systemd 255, Linux 7.0), only `systemd-analyze verify` and services of a normal user were used, mostly for the measurements of memory. How long a stop takes when the storage does not answer was only measured once for each service, with `TimeoutStopSec=10`. Not tested:

- the units as services of the system on systemd 255, and on a physical host
- SELinux in enforcing mode, and hosts with swap
- a lost SSH connection while the commands run. Ctrl+C was only tested without `sudo`.
- a tap that another service creates while the host starts
- `/var/lib/tivisor` on another file system after a restart of the host
- copies of a disk on another file system
- a crash of the host during a save, and exit code 4 of `tivisor save` in a service. Exit code 3 was only imitated.
- whether each setting for the kernel (`ProtectKernelModules=`, `ProtectClock=` and similar) has its effect. TiVisor has no capabilities, so most of them only matter if another setting fails.
