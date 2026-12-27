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
sudo systemctl daemon-reload
```

Then create a VM from `disk.raw`, a raw disk with a system that starts with UEFI and that you can log in to. `qemu-img convert -O raw IMAGE disk.raw` converts other formats. Most cloud images have no password. They need a second disk for cloud-init with your settings, and `qemu-img resize` before the first start, because they are small.

**The files of all VMs are in `/var/lib/tivisor`.** If they need a larger file system, mount it there now, before you create the first VM, and with a line in `/etc/fstab`. This page does not describe how to move VMs that exist already, because that is not tested.

**The commands on this page use the name of the VM from the variable `name`.** Set it here, and again in every new shell. Without it, they only print an error. Two of them, which are hard to undo, need the name written into them instead. The name can have up to 23 lowercase letters and digits, because the name of the user of the VM contains it.

```sh
name=vm1
```

This creates the VM. Run it once for each VM. It never changes a VM that exists already, and stops at the first error:

```sh
sudo sh -eu -s -- "${name:?}" disk.raw <<'END'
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
printf %s "$name" | grep -Eqx '[a-z0-9]{1,23}' || fail "this name is not possible"
case $name in saved | restored) fail "this name is not possible" ;; esac
[ -f "$disk" ] || fail "there is no file $disk"
[ -f examples/systemd/vm.conf ] || fail "this needs the directory with the source of TiVisor"
for path in "$files" "$settings" "$restore_settings"; do
    [ -e "$path" ] || [ -L "$path" ] || continue
    [ -e "$files/vm" ] || fail "$path exists, but not $files/vm, so nothing was changed. docs/systemd.md tells why"
    fail "the VM $name exists already, so nothing was changed. Use another name for another VM"
done

trap 'echo "error: the VM $name is not complete. It has never run" >&2' EXIT
trap 'exit 1' HUP INT TERM
mkdir -p /var/lib/tivisor
# These fail if the directory exists, so nothing below can overwrite a file.
mkdir -m 700 "$files"
mkdir "$settings" "$restore_settings"
useradd --system --user-group --no-create-home --home-dir /nonexistent \
    --shell /usr/sbin/nologin "$user"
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

- **`the VM vm1 is not complete. It has never run`:** correct the reason, [move this VM aside](#remove-a-vm), and create it again.
- **`exists, but not /var/lib/tivisor/vm1/vm`:** the last step of the setup creates this empty file, and the service refuses to start a VM without it. Never create it yourself. If `/var/lib/tivisor` should be on another file system, first make sure that this is mounted: the VM can be complete there. Otherwise, an earlier setup has not finished, and you can move its files aside in the same way.

The settings are in `/etc/systemd/system/tivisor@vm1.service.d/vm.conf`. Change the number of vCPUs, the RAM and the limits there, and run `sudo systemctl daemon-reload` after each change. The [limits](#limits) depend on the RAM and the vCPUs. Both services read this one file through the link, and refuse to start without it. Link the file, not the directory: systemd does not read the settings through a link to a directory.

Start the VM, and see what it does. If `status` cannot connect yet, try it again after a few seconds:

```sh
sudo systemctl start "tivisor@${name:?}"
sudo journalctl --no-pager "--namespace=+tivisor-${name:?}" -u "tivisor@${name:?}"
sudo -u "tivisor-${name:?}" /usr/local/bin/tivisor status --api "/run/tivisor/${name:?}/api"
```

To use its serial port, leave with Ctrl+] and then `q`:

```sh
sudo -u "tivisor-${name:?}" /usr/local/bin/tivisor console --api "/run/tivisor/${name:?}/api"
```

`sudo systemctl enable "tivisor@${name:?}"` also starts it with the host. If a [saved VM](#save-and-restore) or missing settings prevent this, only the journal says so. `systemctl --failed` does not show it.

**Do not run these services as root.** If root starts `tivisor`, it gives up its privileges, but the files of root stay its own, and there is no other user between two VMs. Also do not run other programs as the user of a VM, except the `tivisor` commands on this page: they are outside the limits of its service, so a guest that has taken over the process could use them to get around these. The `tivisor` commands protect themselves against this, but not in the first moment after their start.

**Why the socket has its own directory:** whoever can connect to the management API can do everything with the VM. systemd creates `/run/tivisor/vm1` so that only the user of this VM and root can enter it, and removes it when the process has ended. So no other user can put something at the path before the start, and nothing is left if the process was killed.

### Remove a VM

This stops nothing and deletes nothing. It moves the files and the settings of the VM into a directory such as `/var/lib/tivisor/removed-vm1-20261227-120000`, which only root can enter. [Stop](#stop) the VM first. If the commands stop with an error, correct the reason and run them again before you create another VM. There can be several such directories then. **Write the name of the VM instead of `NAME` in the first line:**

```sh
sudo sh -eu -s -- NAME <<'END'
name=$1
files=/var/lib/tivisor/$name
units=/etc/systemd/system
fail() {
    echo "error: $1, so nothing was changed" >&2
    exit 1
}
printf %s "$name" | grep -Eqx '[a-z0-9]{1,23}' || fail "NAME is not the name of a VM"
[ -d "$files" ] || fail "there is no directory $files"
[ ! -e "/run/tivisor/$name" ] || fail "the VM $name still runs"
new=/var/lib/tivisor/removed-$name-$(date +%Y%m%d-%H%M%S)
mkdir -m 700 "$new"
systemctl disable "tivisor@$name"
! id "tivisor-$name" >/dev/null 2>&1 || userdel "tivisor-$name"
# The files are the last, so after an error these commands can run again.
for path in "$units/tivisor@$name.service.d" "$units/tivisor-restore@$name.service.d" "$files"; do
    [ ! -e "$path" ] || mv -T "$path" "$new/${path##*/}"
done
systemctl daemon-reload
echo "the files of the VM $name are in $new now"
END
```

This directory has the disk, and everything that was saved. Delete it yourself, when you are sure that nobody needs it any more. Also remove what you have added for this VM, because a new user or a new VM can get the same number or name later:

- its line in `/etc/udev/rules.d/99-tivisor.rules`, and the owner of its block devices
- its network interface, and disks in other places
- its [journal](#the-output-of-the-guest) with the output of the guest, and the settings for this

## Stop

```sh
sudo systemctl stop "tivisor@${name:?}" "tivisor-restore@${name:?}"
```

This names both services, because a [restored](#save-and-restore) VM runs in the second one. It presses the power button of the guest. If the guest has not turned its power off after 30 seconds, TiVisor ends the VM, and the guest loses what it has not flushed to its disks. The same happens when the host shuts down.

- `TimeoutStopSec=90` is longer than the 74 seconds that TiVisor needs [at most](../README.md#running-a-vm). Do not make it shorter: systemd would then kill the process, perhaps while it writes to a disk.
- For a guest that needs more than 30 seconds, press the button first and wait: `sudo -u "tivisor-${name:?}" /usr/local/bin/tivisor power-button --api "/run/tivisor/${name:?}/api"`. The service ends when the guest is off.
- A VM that ends because of a signal (exit codes 130 and 143) is not a failure of the service. All other exit codes except for 0 are, and `systemctl is-failed "tivisor@${name:?}"` tells it.
- **The VM never starts again by itself,** except with the host if it is enabled. A restart by the guest stays in the same process. If you change `Restart=` in `tivisor@.service`, a guest that turns its power off must stay off, so do not use `Restart=always`.

## Save and restore

**Nothing here deletes data.** Data that is not needed any more only gets another name, such as `/var/lib/tivisor/vm1/old-20261227-120000-restored`. It contains everything that the guest had in its memory, also its keys and passwords. Delete it yourself, when the guest works and you do not need it any more: each can be as large as the RAM, and the disks of the guests need this space too. **Never give it its old name:** once the guest has run again, its disk has changed, and the old data would destroy its file systems.

### Save a VM

This saves the VM into the directory `/var/lib/tivisor/vm1/saved`, ends it, and waits for that:

```sh
sudo sh -eu -s -- "${name:?}" <<'END'
fail() {
    echo "error: $1" >&2
    exit 1
}
run=/run/tivisor/$1
saved=/var/lib/tivisor/$1/saved
[ ! -e "$saved" ] && [ ! -L "$saved" ] || fail "$saved exists already, so nothing was saved now"
# After Ctrl-C, only `tivisor save` ends, and the rest still happens.
trap : HUP INT TERM
code=0
runuser -u "tivisor-$1" -- /usr/local/bin/tivisor save --api "$run/api" "$saved" --terminate \
    </dev/null || code=$?
if [ "$code" -ne 0 ]; then
    if [ -e "$saved" ]; then
        old=${saved%/*}/old-$(date +%Y%m%d-%H%M%S)-saved
        mv -T "$saved" "$old"
        sync "${saved%/*}"
        echo "the files of this save are in $old now, because perhaps they do not match the disk" >&2
    fi
    fail "tivisor save has ended with exit code $code. See \"If there is an error\" in docs/systemd.md"
fi
timeout 120 sh -c 'while [ -e "$1" ]; do sleep 1; done' sh "$run" ||
    fail "the VM is saved, but its service has not ended yet. Wait until there is no $run"
echo "the VM is saved, and its service has ended"
END
```

**While `saved` exists, `tivisor@vm1` refuses to start,** also with the host. It would change the disk, and the saved VM would not match it any more. Do not change the disk yourself either, for example by mounting it, and do not change the disks in `vm.conf`.

If there is an error:

- **`exists already`:** `saved` is from an earlier save. If you have only pasted the commands twice, the first result counts. If there is still a VM after some minutes, the last point below applies.
- **`exit code`:** the VM is not saved. The message above tells why, and [the README](../README.md#saving-a-vm) what the exit codes mean. **Do not run the commands that `tivisor save` prints:** its files have another name now. See with `sudo -u "tivisor-${name:?}" /usr/local/bin/tivisor status --api "/run/tivisor/${name:?}/api"` whether the VM is still there:
  - **It is running or paused:** then it still has everything. Save it again. If the message says that a new save does not correct the problem, or if you do not want to save it any more, let it continue with `sudo -u "tivisor-${name:?}" /usr/local/bin/tivisor resume --api "/run/tivisor/${name:?}/api"`.
  - **There is no VM any more:** start `tivisor@vm1`. The guest starts from its disk as after a power failure. The files of the save stay, but do not use them: nobody can tell whether the VM has run after the save.
- **The commands or the host were killed during the save:** if there is still a VM, running or paused, [move the old data aside](#start-from-the-disk-instead) and let the VM continue as above. Otherwise, [continue the saved VM](#continue-the-saved-vm). If the save was not complete, the commands there say so.

### Continue the saved VM

**You can run these commands as often as you want. Always use them first when `tivisor@vm1` refuses to start because of `saved` or `restored`,** and start from the disk only if they say so. They start `tivisor-restore@vm1`, and wait until the VM runs. Do not stop the service or the host before that: then nobody knows whether the guest has run. If it fails, correct the reason that they show, and run them again:

```sh
sudo sh -eu -s -- "${name:?}" <<'END'
unit=tivisor-restore@$1
run=/run/tivisor/$1
fail() {
    echo "error: $1" >&2
    exit 1
}
cd "/var/lib/tivisor/$1" || fail "there is no VM $1"
exec 9<.
flock -n 9 || fail "another shell runs these commands just now, so nothing was changed"
show() {
    systemctl show "--property=$1" --value "$unit"
}
is_active() {
    case $(show ActiveState) in
    inactive | failed) return 1 ;;
    esac
}
# Whether the last start of the service has failed before the guest could run.
has_not_run() {
    [ "$(show ActiveState) $(show Result)" = "failed exit-code" ] || return 1
    case $(show ExecMainStatus) in
    0 | 1 | 2 | 2[0-3][0-9] | 24[0-3]) ;;
    *) return 1 ;;
    esac
}
move_aside() {
    old=old-$(date +%Y%m%d-%H%M%S)-restored
    mv -T restored "$old"
    sync .
    echo "the old data is not needed any more. It is in $PWD/$old now"
}

if ! is_active; then
    [ ! -e "$run" ] || fail "the VM runs in the service tivisor@$1, so nothing was changed"
    if [ -e saved/state ]; then
        # The VM has run with this, and was saved again after that.
        [ ! -e restored ] || move_aside
    elif [ ! -e saved ] && [ -e restored/state ]; then
        has_not_run || fail "the guest has perhaps run already, so nothing was changed. Start it from its disk"
        mv -T restored saved
    else
        fail "there is no complete saved VM, so nothing was changed. Start it from its disk"
    fi
    before=$(show InvocationID)
    systemctl start "$unit" || true
    if [ "$(show InvocationID)" = "$before" ]; then
        systemctl status --no-pager --lines=0 "$unit" || true
        fail "systemd has refused to start the service, see above. The saved VM is as before"
    fi
fi
while is_active; do
    if /usr/local/bin/tivisor status --api "$run/api" 2>/dev/null </dev/null |
        grep -Ex 'State: +(running|paused)'; then
        [ ! -e restored ] || move_aside
        echo "the saved VM is back, in the service $unit"
        exit
    fi
    sleep 1
done
has_run=yes
if has_not_run; then
    # Now, because systemd forgets the result when the host restarts.
    [ ! -e restored ] || mv -T restored saved
    sync .
    has_run=no
fi
id=$(show InvocationID)
journalctl --no-pager "--namespace=+tivisor-$1" "INVOCATION_ID=$id" + "_SYSTEMD_INVOCATION_ID=$id" || true
[ $has_run = yes ] ||
    fail "the guest has not run, and the saved VM is complete. Correct the reason, and try it again"
fail "the guest has perhaps run already. Run these commands again. If they say the same, start it from its disk"
END
```

- **The VM belongs to `tivisor-restore@vm1` from then on,** until it ends. After that, start it with `tivisor@vm1` as always.
- The service first renames `saved` to `restored`, and `tivisor@vm1` refuses to start while there is one of them. So the same data is never used twice, also if the host crashes. If you interrupt the commands while the VM starts, run them again: they do the rest.
- The name `restored` only becomes `saved` again if the result of the service proves that the guest has not run: TiVisor has refused to restore the VM (exit codes 1 and 2), or systemd could not start it. **Do not add `ExecStartPost=`, `ExecStop=` or `ExecStopPost=` to the services,** because an error there looks the same.
- **Never enable `tivisor-restore@`, and do not change its `Restart=no`.** `systemctl restart` turns the VM off and does not start it again.

### Start from the disk instead

Use this if you want to give up the saved VM, or if nobody knows whether the guest has run after the save. The guest then starts as after a power failure: this is safe in every case, and only what it had in its memory is lost. **Once it has started, the saved VM can never continue any more.**

This moves everything aside that was saved. **Write the name of the VM instead of `NAME` in the first line:**

```sh
sudo sh -eu -s -- NAME <<'END'
fail() {
    echo "error: $1, so nothing was changed" >&2
    exit 1
}
cd "/var/lib/tivisor/$1" || fail "there is no VM $1"
case $(systemctl show --property=ActiveState --value "tivisor-restore@$1") in
inactive | failed) ;;
*) [ ! -e restored ] || fail "the saved VM runs or starts just now. Run the commands to continue it" ;;
esac
old=old-$(date +%Y%m%d-%H%M%S)
for data in saved restored; do
    [ -e "$data" ] || [ -L "$data" ] || continue
    mv -T "$data" "$old-$data"
    echo "$data is in $PWD/$old-$data now"
done
sync .
END
```

Then start `tivisor@vm1`, unless the VM still runs.

### Rules

- **Before you install another version of TiVisor, continue the saved VMs.** If the format has changed, the new version refuses `saved`, and you need the version that has saved it. Also stop each VM that still runs with the old version, and start it again. Do not save it instead: it would be saved in the old format. [The README](../README.md#restoring-a-saved-vm) tells more about updates.
- **Do not replace `saved` or `restored` by links.** The services refuse to start then.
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
- **A block device:** the guest overwrites it, so make sure with `lsblk` that nothing on the host uses it. The user of the VM must own it. Do not add this user to the group `disk`, which can read all disks of the host. Instead, let a rule for udev change the owner of this one device, which it recognizes by its serial number. This is only for a whole disk. Write your device instead of `/dev/vdb`:

  ```sh
  sudo sh -eu -s -- "${name:?}" /dev/vdb <<'END'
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

  The last line shows the new owner. If it is not possible for your disk, or for a partition, write the rule yourself, with another property that only this device has. `udevadm info /dev/vdb` shows them. Then add `--disk /dev/disk/by-id/NAME` to `TIVISOR_BOTH`, and `DeviceAllow=/dev/disk/by-id/NAME rw`. `ReadWritePaths=` does not need the device.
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

- the blocks of commands on this page, as a normal user with `sudo`, except for the build and the console
- what a process with these settings can open, read and write
- start, reset, stop, a killed process, too little memory, the limits for CPU time and threads, and five saves with all of the RAM in use
- a saved VM when the host restarts, a crash of the host at the start of a restore, failed restores, and a restored VM that is killed
- commands without a name, twice, or at the wrong time: for example, to continue a VM that runs, whose restore has failed, or that was saved again while the old data was still there
- links instead of the saved data, and `/var/lib/tivisor` on a file system that is not mounted later
- a block device, a network interface, and a journal for each VM, also for a restore that fails

On Ubuntu 24.04 (systemd 255, Linux 7.0), only `systemd-analyze verify` and services of a normal user were used, mostly for the measurements of memory. Not tested:

- the units as services of the system on systemd 255, and on a physical host
- SELinux in enforcing mode, and hosts with swap
- a lost SSH connection while the commands run. Ctrl+C was only tested without `sudo`.
- a tap that another service creates while the host starts
- `/var/lib/tivisor` on another file system after a restart of the host
- a crash of the host during a save, and exit code 4 of `tivisor save` in a service. Exit code 3 was only imitated.
- whether each setting for the kernel (`ProtectKernelModules=`, `ProtectClock=` and similar) has its effect. TiVisor has no capabilities, so most of them only matter if another setting fails.
