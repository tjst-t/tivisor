# Running VMs as services of systemd

`examples/systemd/` has units that run each VM as a service of its own, with its own user, and with limits for memory and CPU time. Use them for guests that do not trust each other. For a first look at TiVisor, [try it with Ubuntu](try-ubuntu.md) instead, which needs no installation.

| File | For |
|---|---|
| `tivisor@.service` | Starts the VM `NAME` as `tivisor@NAME` |
| `tivisor-restore@.service` | Continues a [saved VM](#save-and-restore), once |
| `vm.conf` | The settings of one VM for both: arguments, disks, limits |

## What this protects

`tivisor` already [restricts itself](../README.md#running-a-vm) before the guest runs. The units add what it cannot do alone. Assume that a guest finds a bug and takes over the process of its VM. Then it still cannot:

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

You need systemd 255 or newer and a host that passes `cargo run -- check`. Build TiVisor and the firmware as a normal user:

```sh
cargo build --release
scripts/build-firmware.sh
```

Install them and the units. **If there are saved VMs from another version of TiVisor, [restore them first](#rules).**

```sh
sudo install -m 755 target/release/tivisor /usr/local/bin/tivisor
sudo install -D -m 644 .tmp/firmware/OVMF.fd /usr/local/share/tivisor/OVMF.fd
sudo install -m 644 examples/systemd/tivisor*@.service /etc/systemd/system/
```

Then create a VM from `disk.raw`, a raw disk with a system that starts with UEFI and that you can log in to. `qemu-img convert -O raw IMAGE disk.raw` converts other formats. Most cloud images have no password. They need a second disk for cloud-init with your settings, and `qemu-img resize` before the first start, because they are small.

**All commands on this page use the name of the VM from the variable `name`.** Set it here, and again in every new shell. Only the last command to [remove a VM](#remove-a-vm) does not use it, so that a wrong name in it cannot delete anything. The name can have up to 23 lowercase letters and digits, because the name of the user of the VM contains it.

```sh
name=vm1
```

This creates the VM. Run it once for each VM. It never changes a VM that exists already, and stops at the first error:

```sh
sudo sh -eu -s -- "$name" disk.raw <<'END'
umask 022
name=$1 disk=$2
user=tivisor-$name
files=/var/lib/tivisor/$name
units=/etc/systemd/system
settings=$units/tivisor@$name.service.d
restore_settings=$units/tivisor-restore@$name.service.d

fail() {
    echo "error: $1" >&2
    exit 1
}
printf %s "$name" | grep -Eqx '[a-z0-9]{1,23}' || fail "the name of the VM is empty, or not possible"
[ -f "$disk" ] || fail "there is no file $disk"
[ -f examples/systemd/vm.conf ] || fail "this needs the directory with the source of TiVisor"
for path in "$files" "$settings" "$restore_settings"; do
    [ -e "$path" ] || [ -L "$path" ] || continue
    [ -e "$files/vm" ] || fail "$path exists, but not $files/vm. Read below why, before you delete anything"
    fail "the VM $name exists already, so nothing was changed. Use another name for another VM"
done
useradd --system --user-group --no-create-home --home-dir /nonexistent \
    --shell /usr/sbin/nologin "$user" || fail "cannot create the user $user, so nothing was changed"

trap 'echo "error: the VM $name is not complete. It has never run" >&2' EXIT
trap 'exit 1' HUP INT TERM
mkdir -p /var/lib/tivisor
# These fail if the directory exists, so nothing below can overwrite a file.
mkdir -m 700 "$files"
mkdir "$settings" "$restore_settings"
ln -s "../tivisor@$name.service.d/vm.conf" "$restore_settings/vm.conf"
uuid=$(cat /proc/sys/kernel/random/uuid)
sed "s/--uuid UUID/--uuid $uuid/" examples/systemd/vm.conf >"$settings/vm.conf"
cp --sparse=always "$disk" "$files/disk.raw"
chmod 600 "$files/disk.raw"
chown -R "$user:$user" "$files"
systemctl daemon-reload
# The VM does not start without this file, so everything else has to be on the disk before.
sync
touch "$files/vm"
trap - EXIT
echo "the VM $name is ready"
END
```

Go on only if the last line is `the VM vm1 is ready`, with your name. Otherwise, read the message:

- **`the VM vm1 is not complete. It has never run`:** [remove it](#remove-a-vm), correct the reason, and create it again. Do the same if you have just stopped the commands yourself.
- **`exists, but not /var/lib/tivisor/vm1/vm`:** the last step of the setup creates this empty file, and the service refuses to start a VM without it. **Do not delete anything yet.** Either an earlier setup has failed, or this is a complete VM whose files are [in another place](#another-place-for-the-files) that is not mounted. Look for its name in `/etc/fstab`, and for the directory `/var/lib/tivisor/vm1.old`. Only remove the VM if you are sure that it has never run.

The settings are in `/etc/systemd/system/tivisor@vm1.service.d/vm.conf`. Change the number of vCPUs, the RAM and the limits there, and run `sudo systemctl daemon-reload` after each change. The [limits](#limits) depend on the RAM and the vCPUs. Both services read this one file through the link, and refuse to start without it. Link the file, not the directory: systemd does not read the settings through a link to a directory.

Start the VM, and see what it does. If `status` cannot connect yet, try it again after a few seconds:

```sh
sudo systemctl start "tivisor@$name"
sudo journalctl --no-pager "--namespace=+tivisor-$name" -u "tivisor@$name"
sudo -u "tivisor-$name" tivisor status --api "/run/tivisor/$name/api"
```

To use its serial port, leave with Ctrl+] and then `q`:

```sh
sudo -u "tivisor-$name" tivisor console --api "/run/tivisor/$name/api"
```

`sudo systemctl enable "tivisor@$name"` also starts it with the host. If a [saved VM](#save-and-restore) or missing settings prevent this, only the journal says so. `systemctl --failed` does not show it.

**Do not run these services as root.** If root starts `tivisor`, it gives up its privileges, but the files of root stay its own, and there is no other user between two VMs.

**Why the socket has its own directory:** whoever can connect to the management API can do everything with the VM. systemd creates `/run/tivisor/vm1` so that only the user of this VM and root can enter it, and removes it when the process has ended. So no other user can put something at the path before the start, and nothing is left if the process was killed.

### Another place for the files

These commands move the files of a VM to another file system, here to the directory `/srv/large/vm1`, and mount this directory at `/var/lib/tivisor/vm1`. `/srv/large` must be mounted, and needs its own line in `/etc/fstab`, so that it is also mounted after a restart of the host. First stop the VM. After a restore, it runs in the other service, so stop both:

```sh
sudo systemctl stop "tivisor@$name" "tivisor-restore@$name"
```

```sh
sudo sh -eu -s -- "$name" /srv/large <<'END'
name=$1
files=/var/lib/tivisor/$name
place=$2/$name
fail() {
    echo "error: $1, so nothing was changed" >&2
    exit 1
}
[ -n "$name" ] && [ -e "$files/vm" ] || fail "there is no complete VM at $files"
[ ! -e "/run/tivisor/$name" ] || fail "the VM $name still runs"
! mountpoint -q "$files" || fail "$files is in another place already"
[ ! -e "$files.old" ] || fail "$files.old exists"
[ -d "$2" ] || fail "there is no directory $2"
[ "$(stat -c %d "$2")" != "$(stat -c %d "$files")" ] || fail "$2 is not another file system. Is it mounted?"
[ ! -e "$place" ] || fail "$place exists"

trap 'echo "error: this is not finished. Read below before you delete or start anything" >&2' EXIT
trap 'exit 1' HUP INT TERM
cp -a --sparse=always "$files" "$place"
sync
mv -T "$files" "$files.old"
mkdir -m 700 "$files"
printf '\n%s\n' "$place $files none bind,nofail 0 0" >>/etc/fstab
sync
systemctl daemon-reload
mount "$files"
trap - EXIT
echo "the files of the VM $name are in $place now"
END
```

If the last line says that the files are there now, start the VM. When it works, delete the directory `/var/lib/tivisor/vm1.old`. It has the old disk, so never use it again after the VM has run.

**If this was not finished,** for example because the host has crashed, do not start the VM yet. Look at what is there:

- **`/var/lib/tivisor/vm1/vm` exists, and `vm1.old` does not:** nothing has changed. Delete the incomplete copy `/srv/large/vm1`, and move the VM again.
- **`vm1.old` exists, and `/etc/fstab` has no line for the VM:** the VM has not run with the copy. Delete `/srv/large/vm1`, and the empty directory `/var/lib/tivisor/vm1` with `rmdir`. Give `vm1.old` the name `vm1` again, and move the VM again.
- **`vm1.old` exists, and `/etc/fstab` has the line:** the copy is complete. **Do not go back to `vm1.old`,** because the VM can already have run with the copy. Correct the reason, and mount the copy. The last command must show `vm` and the disk:

  ```sh
  sudo systemctl daemon-reload
  sudo mount "/var/lib/tivisor/$name"
  sudo ls "/var/lib/tivisor/$name"
  ```

**Never create the file `vm` yourself.** If `/srv/large` is not mounted, `/var/lib/tivisor/vm1` is empty. A [saved VM](#save-and-restore) is then invisible, and only the missing file `vm` prevents that the VM starts and changes its disk.

**Do not use links,** neither for this directory nor for `saved` below. The service refuses to start if `saved` or `restored` is a link.

### Remove a VM

**This deletes its disk and what was saved.** First stop the VM. After a restore, it runs in the other service, so stop both:

```sh
sudo systemctl disable "tivisor@$name"
sudo systemctl stop "tivisor@$name" "tivisor-restore@$name"
```

Then delete what you have added yourself for this VM. Do this before the next commands, because a new user or a new VM can get the same number or name later, and with it the files and disks that are left:

- its line in `/etc/udev/rules.d/99-tivisor.rules`. Run `sudo udevadm control --reload` and `sudo udevadm trigger --settle` with the device after that.
- its line in `/etc/fstab`. Run `sudo umount /var/lib/tivisor/vm1`, and delete the directory that was mounted there.
- its [journal](#the-output-of-the-guest) with the output of the guest: stop `systemd-journald@tivisor-vm1.socket`, `systemd-journald-varlink@tivisor-vm1.socket` and `systemd-journald@tivisor-vm1.service`. Then delete `/etc/systemd/journald@tivisor-vm1.conf`, and the directories in `/var/log/journal` and `/run/log/journal` whose names end with `.tivisor-vm1`.
- its network interface, disks in other places, and `/var/lib/tivisor/vm1.old`.

At the end, delete the VM. **Write its name instead of `NAME` in the first line,** and check it, because nothing brings the disk back:

```sh
sudo sh -eu -s -- NAME <<'END'
name=$1
files=/var/lib/tivisor/$name
fail() {
    echo "error: $1, so nothing was deleted" >&2
    exit 1
}
printf %s "$name" | grep -Eqx '[a-z0-9]{1,23}' || fail "NAME is not the name of a VM"
[ ! -e "/run/tivisor/$name" ] || fail "the VM $name still runs"
! mountpoint -q "$files" || fail "$files is still mounted"
rm -rf "$files" "/etc/systemd/system/tivisor@$name.service.d" \
    "/etc/systemd/system/tivisor-restore@$name.service.d"
! id "tivisor-$name" >/dev/null 2>&1 || userdel "tivisor-$name"
systemctl daemon-reload
echo "the VM $name is removed"
END
```

## Stop

```sh
sudo systemctl stop "tivisor@$name" "tivisor-restore@$name"
```

This names both services, because a [restored](#save-and-restore) VM runs in the second one. It presses the power button of the guest. If the guest has not turned its power off after 30 seconds, TiVisor ends the VM, and the guest loses what it has not flushed to its disks. The same happens when the host shuts down.

- `TimeoutStopSec=90` is longer than the 74 seconds that TiVisor needs [at most](../README.md#running-a-vm). Do not make it shorter: systemd would then kill the process, perhaps while it writes to a disk.
- For a guest that needs more than 30 seconds, press the button first and wait: `sudo -u "tivisor-$name" tivisor power-button --api "/run/tivisor/$name/api"`. The service ends when the guest is off.
- A VM that ends because of a signal (exit codes 130 and 143) is not a failure of the service. All other exit codes except for 0 are, and `systemctl is-failed "tivisor@$name"` tells it.
- **The VM never starts again by itself,** except with the host if it is enabled. A restart by the guest stays in the same process. If you change `Restart=` in `tivisor@.service`, a guest that turns its power off must stay off, so do not use `Restart=always`.

## Save and restore

Save a VM into the directory `saved`, always with `--terminate`, and wait until its service has ended:

```sh
saved=/var/lib/tivisor/$name/saved
if sudo test -e "$saved"; then
    echo "error: $saved exists already, so nothing was saved now"
elif sudo -u "tivisor-$name" tivisor save --api "/run/tivisor/$name/api" "$saved" --terminate
    code=$?
    [ "$code" -ne 0 ]; then
    echo "error: tivisor save has ended with exit code $code"
elif timeout 120 sh -c 'while [ -e "$1" ]; do sleep 1; done' sh "/run/tivisor/$name"; then
    echo "the VM is saved, and its service has ended"
else
    echo "error: the VM is saved, but its service has not ended yet"
fi
```

**Go on only when the last line says `the VM is saved, and its service has ended`.** Otherwise, [read below](#if-tivisor-save-fails) what to do.

**While `saved` exists, `tivisor@vm1` refuses to start,** also with the host. It would change the disk, and the saved VM would not fit to it any more. To continue the VM, start the other service:

```sh
unit=tivisor-restore@$name
before=$(systemctl show --property=InvocationID --value "$unit")
sudo systemctl start "$unit"
id=$(systemctl show --property=InvocationID --value "$unit")
[ "$id" != "$before" ] || echo "error: nothing was started, and nothing has changed"
```

This first renames the directory `saved` to `restored`, so that the same data is never used twice. If the error `nothing was started` appears, the service has refused to start, or the VM still runs. `systemctl status "$unit"` and the message of systemd show the reason. Correct it, and run the commands again. If you have only pasted them twice, the VM can run, or its restore can have failed: look at [the result](#if-the-restore-fails).

Then look at the journal of this start only, and not of earlier ones. Repeat this until it tells the result. It prints nothing if the last commands have started nothing:

```sh
[ "$id" != "$before" ] && sudo journalctl --no-pager "--namespace=+tivisor-$name" \
    "INVOCATION_ID=$id" + "_SYSTEMD_INVOCATION_ID=$id"
```

When it says `restored the saved VM`, the VM runs and belongs to this service: stop it with `sudo systemctl stop "tivisor-restore@$name"`. **Only then delete the old data,** which contains everything that the guest had in its memory. As long as it is there, `tivisor@vm1` refuses to start:

```sh
sudo rm -r "/var/lib/tivisor/$name/restored"
```

### If the restore fails

The data stays complete. **Do not delete anything yet, and do not start `tivisor@vm1`:** perhaps the saved VM can still continue. Nothing gives the data its old name by itself, because this is only right if the guest has not run. First look which directories there are:

```sh
sudo ls "/var/lib/tivisor/$name"
```

- **Only `saved`:** no restore has used the data yet, for example because the host has crashed before the new name was stored. If `tivisor save` has ended with 0, correct the reason, and start `tivisor-restore@vm1` again. If not, first read [below](#if-tivisor-save-fails) whether you may restore it.
- **Both `saved` and `restored`:** the old data was not deleted after an earlier restore. The VM has run after that, and was saved again. So `saved` is the newer one, and was not used. **Never delete `saved` here.** Delete `restored`. Then go on as if there were only `saved`.
- **Only `restored`:** go on here.

The result of the last start tells it:

```sh
systemctl show --property=ActiveState,Result,ExecMainStatus "tivisor-restore@$name"
```

| Result | Meaning |
|---|---|
| `ActiveState=active` or `activating` | The service still runs. Look at its journal, as above, and do nothing here |
| `ActiveState=failed`, `Result=exit-code`, and `ExecMainStatus=1` or `2` | TiVisor has refused, and the guest has not run |
| `ActiveState=failed`, `Result=exit-code`, and `ExecMainStatus=` 0 or 200 to 243 | TiVisor was not started, for example because the user does not exist |
| Anything else, also after a restart of the host | This does not tell whether the guest has run |

**If TiVisor has refused or was not started,** correct what the journal says, give the data its old name, and start the service again. The commands check the result once more:

```sh
sudo sh -eu -s -- "$name" <<'END'
fail() {
    echo "error: $1, so nothing was changed" >&2
    exit 1
}
result() {
    systemctl show "--property=$1" --value "$unit"
}
unit=tivisor-restore@$1
cd "/var/lib/tivisor/$1"
[ ! -e saved ] && [ ! -L saved ] || fail "there is a newer saved VM"
[ ! -e "/run/tivisor/$1" ] || fail "the VM still runs"
[ "$(result ActiveState) $(result Result)" = "failed exit-code" ] || fail "the guest has perhaps run"
case $(result ExecMainStatus) in
0 | 1 | 2 | 2[0-3][0-9] | 24[0-3]) ;;
*) fail "the guest has perhaps run" ;;
esac
mv -T restored saved
echo "the saved VM can be restored again"
END
```

**If the result does not tell whether the guest has run, do not give the data its old name:** if the guest has run, its disk has changed, and the saved VM would destroy its file systems. Look for `restored the saved VM` in the journal of all starts, also of those before a restart of the host:

```sh
sudo journalctl --no-pager "--namespace=+tivisor-$name" -u "tivisor-restore@$name"
```

- If the last start of the service says it, the guest has run, and its disk is newer than the saved data. Delete `restored`, and start `tivisor@vm1`. The guest then starts from its disk as after a power failure.
- If you are not sure, treat the disk as newer, but delete nothing: move `restored` to another name, for example `old`, and start `tivisor@vm1`. Starting from the disk is safe in both cases. Only what the guest had in its memory is lost. Delete `old` when the guest works. To keep the other possibility open, copy the disk before that start: the saved data never fits to a disk again on which the guest has started.

### If `tivisor save` fails

**[Read what the exit code means](../README.md#saving-a-vm)**, which the last line shows, and what the message of `tivisor save` says before you start or delete anything.

- **If `saved` exists already,** nothing was saved now, and `saved` is from an earlier save. If you have only pasted the commands twice, the first result counts. Do not delete `saved`: it can be the only copy of what the guest had in its memory.
- **With exit code 1,** this command has not saved the VM. The message tells what the VM does.
- **With exit code 3, `saved` is complete, but TiVisor has not ended the VM.** Look at `sudo systemctl status "tivisor@$name" "tivisor-restore@$name"`:
  - **If the VM still runs or is paused,** the message tells what has happened. If it has continued since the save, delete `saved` at once. **`tivisor-restore@vm1` does not always find out that it is too old, and would then destroy the file systems of the guest.**
  - **If neither service is active, the VM is gone, and it can have run after the save.** Do not restore `saved`. Move it to another name, for example `old`, and start `tivisor@vm1`. The guest then starts from its disk as after a power failure.
- **With exit code 4, delete nothing.** The files in `saved` can be the only copy of what the guest had in its memory, also if their names end with `.partial`. The README tells how to give them their names. Only restore them if you know that the VM has not run after the save. If you do not know it, start from the disk, as described [above](#if-the-restore-fails) for `restored`.
- **If you save the VM again into another directory,** give this directory the name `saved` when the VM has ended, because the service only restores this one. Move the old one away first, and start neither service before that.
- **If the last line says that the service has not ended yet,** the saved VM is complete, but its process needs longer to end. Wait until `/run/tivisor/vm1` does not exist any more.

### Rules

- **Never enable `tivisor-restore@`, and do not change its `Restart=no`.** It has no `[Install]` section for this reason. `systemctl restart "tivisor-restore@$name"` turns the VM off and does not start it again.
- **While `saved` exists, do not change the disk,** not even by mounting it or from a backup, and do not change the order of the disks in `vm.conf`.
- **Without `--terminate`, use another directory,** for example to copy the disks during the pause. The service does not look at it.
- **Before you install another version of TiVisor, restore the saved VMs.** If the format has changed, the new version refuses `saved`, and you need the version that has saved it. Also stop each VM that still runs with the old version, and start it again. Do not save it instead: it would be saved in the old format. [The README](../README.md#restoring-a-saved-vm) tells more about updates.
- To give up a saved VM, delete `saved` and start `tivisor@vm1`. What the guest had in its memory is lost.
- Do not save to a `tmpfs` such as `/dev/shm`. Its content counts for `MemoryMax=` until you delete it, and the host kills the VM during the save.

## Limits

**Memory:** set `MemoryMax=` to the RAM, plus 1/64 of it, plus 256 MiB. If the process needs more, the kernel kills it, and the guest loses what it has not flushed.

| RAM | `MemoryMax=` |
|---|---|
| 1024 MiB | `1296M` |
| 2048 MiB | `2336M` |
| 8192 MiB | `8576M` |
| 65536 MiB | `66816M` |

The largest VM in the measurements had 16 GiB, so the last value is only calculated. This is enough for 64 vCPUs and 8 disks. Add 0.5 MiB for each vCPU and 10 MiB for each disk above that, and the size of the kernel and the initramfs if you start them directly and they are larger than 64 MiB together. Most of it is for `tivisor save`, which writes through the page cache: with 64 MiB more than the RAM, the kernel killed a VM of 2 GiB during a save. The numbers come from [measurements](spec/05-isolation/02-design.md#51-systemd-の設定例に入れるもの).

**CPU time:** `CPUQuota=` limits the vCPUs together with the threads for disks, the network and the API. With 100% for each vCPU, a guest that uses all its vCPUs and its disks gets a little less than the full vCPUs. A smaller value slows the VM down.

**Threads:** `TasksMax=600` is enough for the largest VM.

## Other disks, and the network

- **More disk files:** add `--disk` to `TIVISOR_BOTH`, and the path to `ReadWritePaths=`. A file for `--read-only-disk` only has to be readable for the user of the VM. Both services need the same disks in the same order.
- **A block device:** the guest overwrites it, so make sure with `lsblk` that nothing on the host uses it. The user of the VM must own it. Do not add this user to the group `disk`, which can read all disks of the host. Instead, let a rule for udev change the owner of this one device, which it recognizes by its serial number. The commands are only for a whole disk, and add nothing for a partition, because its serial number is the one of the whole disk. Use your device instead of `/dev/vdb`:

  ```sh
  device=/dev/vdb
  serial=$(udevadm info --query=property --property=ID_SERIAL --value "--name=$device")
  type=$(udevadm info --query=property --property=DEVTYPE --value "--name=$device")
  echo "the serial number is: $serial"
  echo "the type is: $type"
  [ -n "$serial" ] && [ "$type" = disk ] && [ -n "$name" ] &&
      echo "SUBSYSTEM==\"block\", ENV{DEVTYPE}==\"disk\", ENV{ID_SERIAL}==\"$serial\", OWNER=\"tivisor-$name\"" |
      sudo tee -a /etc/udev/rules.d/99-tivisor.rules
  sudo udevadm control --reload
  sudo udevadm trigger --settle "$device"
  ls -lL "$device"
  ```

  The last line shows the new owner. If there is no serial number, or for a partition, write the rule yourself, with another property that only this device has. `udevadm info "$device"` shows them. Then add `--disk /dev/disk/by-id/NAME` to `TIVISOR_BOTH`, and `DeviceAllow=/dev/disk/by-id/NAME rw`. `ReadWritePaths=` does not need the device.
- **A network interface:** create the tap for the user of the VM, for example with `ip tuntap add vm1 mode tap user tivisor-vm1 vnet_hdr` and `ip link set vm1 up`. Then add `--nic vm1,MAC` to `TIVISOR_BOTH`, and `DeviceAllow=/dev/net/tun rw`. The units do not create the tap, and one from `ip tuntap` is gone after a restart of the host. If something else creates it at the start of the host, let the VM wait for it, with this at the top of `vm.conf`:

  ```
  [Unit]
  Wants=sys-subsystem-net-devices-vm1.device
  After=sys-subsystem-net-devices-vm1.device
  ```
- **Arguments with spaces** need single quotes: `--cmdline 'console=ttyS0 root=/dev/vda'`. Write `%%` for `%`.

## The output of the guest

The units discard what the guest prints at its serial port, because it could fill the journal of the host. `tivisor console` shows it from the moment you connect. To keep it, give the VM a journal of its own, with limits of its own, for example `SystemMaxUse=` in `/etc/systemd/journald@tivisor-vm1.conf` ([journald.conf](https://www.freedesktop.org/software/systemd/man/latest/journald.conf.html)). In `vm.conf`:

```
StandardOutput=journal
LogNamespace=tivisor-%i
```

`sudo journalctl --namespace=tivisor-vm1` then shows the output, and also the messages of TiVisor, which are not in the normal journal any more. The messages of systemd about the service stay in the normal journal. The commands above show both, because of the `+` in their option. The guest can print any text, also one that looks like a message of TiVisor.

## What was tested

`scripts/systemd-tests.sh` uses the units as services of the system, in a VM with Debian 13 (systemd 257, Linux 6.12), and does not change your host. It tests:

- the commands of this page in their order, except for the build and the console
- what a process with these settings can open, read and write
- start, reset, stop, a killed process, too little memory, the limits for CPU time and threads, and five saves with all of the RAM in use
- a saved VM when the host restarts, a crash of the host at the start of a restore, failed restores, and a restored VM that is killed
- commands that are used at the wrong time: the setup of a VM that exists or is not complete, a save and a restore while they are not possible, and the removal of a VM that runs
- links instead of the saved data, and files that are moved to another file system, also if it is not mounted later
- a block device, a network interface, and a journal for each VM, also for a restore that fails

On Ubuntu 24.04 (systemd 255, Linux 7.0), only `systemd-analyze verify` and services of a normal user were used, mostly for the measurements of memory. Not tested:

- the units as services of the system on systemd 255, and on a physical host
- SELinux in enforcing mode, and hosts with swap
- a tap that another service creates while the host starts
- files in another place after a restart of the host
- whether each setting for the kernel (`ProtectKernelModules=`, `ProtectClock=` and similar) has its effect. TiVisor has no capabilities, so most of them only matter if another setting fails.
