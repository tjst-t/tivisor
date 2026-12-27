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
- a guest that uses its disks and its network so much that others become slow. The units have no limits for this.

## Set up a VM

You need systemd 255 or newer and a host that passes `cargo run -- check`. Build TiVisor and the firmware as a normal user:

```sh
cargo build --release
scripts/build-firmware.sh
```

Install them and the units:

```sh
sudo install -m 755 target/release/tivisor /usr/local/bin/tivisor
sudo install -D -m 644 .tmp/firmware/OVMF.fd /usr/local/share/tivisor/OVMF.fd
sudo install -m 644 examples/systemd/tivisor*@.service /etc/systemd/system/
```

Then create the VM `vm1` from `disk.raw`, a raw disk with a system that starts with UEFI and that you can log in to. `qemu-img convert -O raw IMAGE disk.raw` converts other formats. Most cloud images have no password. They need a second disk for cloud-init with your settings, and `qemu-img resize` before the first start, because they are small. Run this once for each VM, with its name instead of `vm1` everywhere:

```sh
sudo useradd --system --user-group --no-create-home --home-dir /nonexistent \
    --shell /usr/sbin/nologin tivisor-vm1
sudo install -d -m 755 /var/lib/tivisor
sudo install -d -m 700 -o tivisor-vm1 -g tivisor-vm1 /var/lib/tivisor/vm1
sudo cp --sparse=always disk.raw /var/lib/tivisor/vm1/disk.raw
sudo chown tivisor-vm1:tivisor-vm1 /var/lib/tivisor/vm1/disk.raw
sudo chmod 600 /var/lib/tivisor/vm1/disk.raw

sudo install -d /etc/systemd/system/tivisor@vm1.service.d
sudo install -d /etc/systemd/system/tivisor-restore@vm1.service.d
sudo ln -s ../tivisor@vm1.service.d/vm.conf /etc/systemd/system/tivisor-restore@vm1.service.d/vm.conf
sed "s/--uuid UUID/--uuid $(cat /proc/sys/kernel/random/uuid)/" examples/systemd/vm.conf |
    sudo tee /etc/systemd/system/tivisor@vm1.service.d/vm.conf
sudo systemctl daemon-reload
```

Change the number of vCPUs, the RAM and the limits in this `vm.conf`, and run `sudo systemctl daemon-reload` after each change. The [limits](#limits) depend on the RAM and the vCPUs. Both services read this one file through the link, and refuse to start without it. Link the file, not the directory: systemd does not read the settings through a link to a directory. The name of a VM can have up to 23 characters, because the name of its user contains it, and should only consist of lowercase letters and digits.

Start the VM, and see what it does. If `status` cannot connect yet, try it again after a few seconds:

```sh
sudo systemctl start tivisor@vm1
sudo journalctl --no-pager -u tivisor@vm1
sudo -u tivisor-vm1 tivisor status --api /run/tivisor/vm1/api
```

To use its serial port, leave with Ctrl+] and then `q`:

```sh
sudo -u tivisor-vm1 tivisor console --api /run/tivisor/vm1/api
```

`sudo systemctl enable tivisor@vm1` also starts it with the host. If a [saved VM](#save-and-restore) or missing settings prevent this, only the journal says so. `systemctl --failed` does not show it. To remove the VM, stop and disable it, and delete the user, `/var/lib/tivisor/vm1`, and the two directories in `/etc/systemd/system`.

**Do not run these services as root.** If root starts `tivisor`, it gives up its privileges, but the files of root stay its own, and there is no other user between two VMs.

**Why the socket has its own directory:** whoever can connect to the management API can do everything with the VM. systemd creates `/run/tivisor/vm1` so that only the user of this VM and root can enter it, and removes it when the process has ended. So no other user can put something at the path before the start, and nothing is left if the process was killed.

## Stop

`sudo systemctl stop tivisor@vm1` presses the power button of the guest. If the guest has not turned its power off after 30 seconds, TiVisor ends the VM, and the guest loses what it has not flushed to its disks. The same happens when the host shuts down.

- `TimeoutStopSec=90` is longer than the 74 seconds that TiVisor needs [at most](../README.md#running-a-vm). Do not make it shorter: systemd would then kill the process, perhaps while it writes to a disk.
- For a guest that needs more than 30 seconds, press the button first and wait: `sudo -u tivisor-vm1 tivisor power-button --api /run/tivisor/vm1/api`. The service ends when the guest is off.
- A VM that ends because of a signal (exit codes 130 and 143) is not a failure of the service. All other exit codes except for 0 are, and `systemctl is-failed tivisor@vm1` tells it.
- **The VM never starts again by itself,** except with the host if it is enabled. A restart by the guest stays in the same process. If you change `Restart=` in `tivisor@.service`, a guest that turns its power off must stay off, so do not use `Restart=always`.

## Save and restore

Save a VM into the directory `saved`, always with `--terminate`:

```sh
sudo -u tivisor-vm1 tivisor save --api /run/tivisor/vm1/api /var/lib/tivisor/vm1/saved --terminate
```

**While `saved` exists, `tivisor@vm1` refuses to start,** also with the host. It would change the disk, and the saved VM would not fit to it any more. To continue the VM, start the other service:

```sh
sudo systemctl start tivisor-restore@vm1
id=$(systemctl show --property=InvocationID --value tivisor-restore@vm1)
sudo journalctl --no-pager INVOCATION_ID=$id + _SYSTEMD_INVOCATION_ID=$id
```

The last two lines show the journal of this start only, not of earlier ones. Repeat the last one until it tells the result.

This first renames the directory `saved` to `restored`, so that the same data is never used twice. When the journal says `restored the saved VM`, the VM runs and belongs to this service: stop it with `sudo systemctl stop tivisor-restore@vm1`. **Then delete the old data,** which contains everything that the guest had in its memory. As long as it is there, `tivisor@vm1` refuses to start:

```sh
sudo rm -r /var/lib/tivisor/vm1/restored
```

**If the restore fails,** the data stays complete, mostly in `restored`. Nothing gives it its old name by itself, because this is only right if the guest has not run. Look at the journal of this start:

| The journal says | Meaning |
|---|---|
| `status=1/FAILURE` or `status=2/INVALIDARGUMENT`, and nothing says `restored the saved VM` | TiVisor has refused, and the guest has not run |
| `Failed to start tivisor-restore@vm1.service` | TiVisor was not started, for example because the user does not exist |
| Anything else, or you do not know, for example because the host has crashed | The guest may have run and changed its disk |

In the first two cases, correct what the journal says, give the data its old name if it is not still `saved`, and start the service again:

```sh
sudo mv -T /var/lib/tivisor/vm1/restored /var/lib/tivisor/vm1/saved
```

If there is both a `saved` and a `restored`, the older one was not deleted. `saved` is the newer one then, and was not used: delete `restored`, and start the service again.

**In the last case, do not use `mv`:** the guest would destroy its file systems. Delete `restored`, and start `tivisor@vm1`. The guest then starts from its disk as after a power failure.

- **Never enable `tivisor-restore@`, and do not change its `Restart=no`.** It has no `[Install]` section for this reason. `systemctl restart tivisor-restore@vm1` turns the VM off and does not start it again.
- **If `tivisor save` does not end with 0, read [what the exit code means](../README.md#saving-a-vm)** before you start anything. With exit code 3, `saved` is complete, but the VM has not ended. If it has continued since the save, delete `saved` at once. **`tivisor-restore@vm1` does not always find out that it is too old, and would then destroy the file systems of the guest.**
- **While `saved` exists, do not change the disk,** not even by mounting it or from a backup, and do not change the order of the disks in `vm.conf`.
- **Without `--terminate`, use another directory,** for example to copy the disks during the pause. The service does not look at it.
- To give up a saved VM, delete `saved` and start `tivisor@vm1`.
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
- **A block device:** the user of the VM must own it. Do not add this user to the group `disk`, which can read all disks of the host. A rule for udev in `/etc/udev/rules.d/99-tivisor.rules` changes the owner of one device, here of a disk with the serial number `SERIAL`:

  ```
  SUBSYSTEM=="block", ENV{ID_SERIAL}=="SERIAL", OWNER="tivisor-vm1"
  ```

  Then add `--disk /dev/disk/by-id/NAME` to `TIVISOR_BOTH`, and `DeviceAllow=/dev/disk/by-id/NAME rw`. `ReadWritePaths=` does not need the device.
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

`journalctl --namespace=tivisor-vm1` then shows the output, and also the messages of TiVisor, which are not in the normal journal any more. So add this option to the commands above. The guest can print any text, also one that looks like a message of TiVisor.

## What was tested

`scripts/systemd-tests.sh` uses the units as services of the system, in a VM with Debian 13 (systemd 257, Linux 6.12), and does not change your host. It tests:

- the commands of this page in their order, except for the build and the console
- what a process with these settings can open, read and write
- start, reset, stop, a killed process, too little memory, the limits for CPU time and threads, and five saves with all of the RAM in use
- a saved VM when the host restarts, a crash of the host at the start of a restore, failed restores, and a restored VM that is killed
- a block device, a network interface, and a journal for each VM

On Ubuntu 24.04 (systemd 255, Linux 7.0), only `systemd-analyze verify` and services of a normal user were used, mostly for the measurements of memory. Not tested:

- the units as services of the system on systemd 255, and on a physical host
- SELinux in enforcing mode, and hosts with swap
- a tap that another service creates while the host starts
- whether each setting for the kernel (`ProtectKernelModules=`, `ProtectClock=` and similar) has its effect. TiVisor has no capabilities, so most of them only matter if another setting fails.
