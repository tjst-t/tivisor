# Changelog

Before version 1.0, every version can change the arguments and the management API. The section of a version says what you have to change. Saved VMs of a version 0.N can be restored by all versions 0.N and 0.(N+1) that were released later, as [this page](docs/save-restore.md#updating-tivisor) explains. That begins with 0.1.0.

## 0.2.0 (not released yet)

- **Experimental:** a VM that keeps its UEFI variables (`--variables-with`) can be saved, and restored with `tivisor-variables serve --for-restore` and `tivisor restore --variables-with`. TiVisor 0.1.0 cannot restore such a VM. See [UEFI variables](docs/uefi-variables.md#save-and-restore-such-a-vm)
- `tivisor run` and `tivisor restore` have `--shutdown-timeout SECONDS`: how long the guest can take to turn its power off after SIGINT or SIGTERM. Without it, this is 30 seconds as before. See [Signals](docs/running.md#signals)
- The example services for systemd wait up to 240 seconds (`TimeoutStopSec=`) instead of 90 before systemd kills a VM, so they are enough for `--shutdown-timeout` up to 180. This only makes a difference if TiVisor cannot end by itself, for example because the storage does not answer: a stop can then take about 20 minutes. **If you use the examples of 0.1.0,** install both services again as [the steps for an update](docs/systemd.md#updating-tivisor) say, or, before you use `--shutdown-timeout`, set `TimeoutStopSec=` in the `vm.conf` of the VM to at least 60 seconds more than that
- `--memory-allocation hugetlb-2m` and `hugetlb-1g`: the RAM of a VM is in pages of 2 MiB or 1 GiB that the administrator of the host has reserved. A saved VM can continue in them too, whatever it had before. See [RAM](docs/running.md#ram)
- With `--paused`, the message `the VM waits for tivisor resume` comes only when `tivisor resume` and `tivisor save` can be used. Before, a command directly after it was sometimes refused, because the VM was still being created
- `tivisor restore --saved-with ram-fd=M,state-fd=N` gets the two files of a saved VM as open descriptors instead of a directory, so the user of TiVisor needs no access to them. See [Files that are already open](docs/running.md#files-that-are-already-open)
- Every command shows its own help: `tivisor COMMAND --help` or `tivisor help COMMAND`. `tivisor help` only lists the commands now, and `tivisor run --help` shows what a start needs. `--help` has to be directly after the command
- `tivisor` says more exactly why it cannot open `/dev/kvm`: whether the group is missing, or a service or container does not allow the device
- `scripts/try-ubuntu.sh ssh` and `console` can be used directly after `start`, also from several terminals: they wait until the VM has started, and end if the start fails. `start` checks before the download whether you can use `/dev/net/tun`. A VM of 0.1.0 can still be used, but `ssh` can then fail in the first moment of a start, and works again after that
- `tivisor-vm` for systemd says if there is no VM with this name, and has `help`. While `tivisor-vm continue` waits for a VM that is ending, it says that, and no longer that the VM has not started yet. To get this, install the script again as [the steps for an update](docs/systemd.md#updating-tivisor) say
- **Experimental:** `tivisor-launch` starts `tivisor` with a user and a network namespace of its own, passes taps and block devices to it, lets another user operate the VM, and refuses a VM without limits, if a process of the last one is left, or if another user could replace the programs that it starts. With `--saved DIR`, it restores a VM that this other user has saved. With `--variables STORE`, it also starts `tivisor-variables`, as a third user, so that a guest that has taken over `tivisor` cannot use the files of the store. It has to be built from the source. See [Starting the VMM as a user of its own](docs/launcher.md)
- **Experimental:** services for systemd for a VM that keeps its UEFI variables: `tivisor-vm create NAME DISK --variables`, and then the same commands of `tivisor-vm` as for other VMs. They use `tivisor-launch`, with three users for each VM. The services for other VMs stay as they are. See [A VM that keeps its UEFI variables](docs/systemd.md#a-vm-that-keeps-its-uefi-variables)
- **Experimental:** `--ownership-claim discards-saved`, for a VM with `--variables-with`, now always gives the VM a new VM Generation ID, like `rolled-back`. So it is also right after you have set the disks back, and unlike `rolled-back`, it still refuses older UEFI variables. In 0.1.0, it kept the ID, and was only for disks that nobody had set back
- **Experimental:** if `tivisor-variables` fails, `tivisor reset` can start the VM again with another process for its UEFI variables. This needs `tivisor-variables keep`, `--variables-with renew-fd=M,fd=N` and `--failure-timeout`. `tivisor-launch --variables` starts `keep` and passes the descriptors, and the services for a VM that keeps its UEFI variables wait 600 seconds for the reset. During this time, the service of a VM that has failed for any reason is not `failed` yet; `TIVISOR_FAILURE_TIMEOUT` in its `vm.conf` changes this. If that file has `--failure-timeout` itself, remove it, because the VM does not start with it any more. `tivisor status` and `GetStatus` (`can_restart`) tell whether a reset is possible. Without these arguments, the VM ends as before. See [UEFI variables](docs/uefi-variables.md#if-the-process-with-the-variables-fails)
- Management API, only for a VM that keeps its UEFI variables: if they have failed, `GetStatus` and the error `OperationBlocked` now have both `uefi_vars_fault` and `vm_failed` in `blockers`. In 0.1.0, `vm_failed` was missing. The `actions` of both only contain `reset` if a reset would be accepted. The event `device_failed` with the code `uefi_variables` can come again after such a reset, once for each process that fails
- `tivisor restore --time real`: the advance itself no longer makes `kvm-clock` go back, which was less than a microsecond, and more if the guest has another TSC frequency than the host. `kvm-clock` can now differ slightly more from the real time after the restore. See [Restoring a saved VM](docs/save-restore.md#restoring-a-saved-vm)
- `tivisor restore`: if a VM was moved to a host with another TSC frequency, `kvm-clock` of the guest does not go back any more at the next restore. In 0.1.0, it went back by about 1 millisecond for each hour that the VM had run there, also with `--time saved`. Linux usually uses `tsc`, for which the time did not go back. VMs that 0.1.0 has saved profit too. It also does not go back any more when such a guest uses a vCPU for the first time long after the restore or after a reset. Not solved for guests whose vCPUs have no common clock. A guest that turns on a CPU for the first time long after its start should use `tsc`, as [Time](docs/running.md#time) explains. See [Restoring a saved VM](docs/save-restore.md#restoring-a-saved-vm)
- An internal error of TiVisor in one virtio device now stops only this device until the guest resets it, also while the devices are being stopped, continued or started. Before, a save or a pause could fail, the other devices could stay stopped, or the VM could end. We know of no such error in TiVisor; a test caused it on purpose
- `tivisor save` shows the ID of the saved data, which `tivisor saved show` prints too, and which the messages about an ownership record use. In the management API, the type `Job` has `saved_id` after a successful save (feature `Job.saved_id`). See [Saving a VM](docs/save-restore.md#saving-a-vm)
- `tivisor-variables` does not show `chown` and `chmod` commands any more if the owner or the permissions of a store are wrong. **Do not use the commands that 0.1.0 shows:** as root, in a directory that belongs to another user, they can change a file outside of the store, because they follow links. The new steps are in [UEFI variables](docs/uefi-variables.md#if-the-owner-or-the-permissions-of-the-store-are-wrong)

## 0.1.0 (2026-12-30)

The first version. It runs Linux guests on Linux hosts with an Intel CPU.

**What it can do:**

- Start a VM from a disk with UEFI firmware, or start a Linux kernel directly, with up to 255 vCPUs
- Disks (virtio-blk, raw files and block devices) and network interfaces (virtio-net, connected to a tap). Each has a thread of its own, so a busy one does not delay the others
- Optionally pause the VM, instead of giving the guest an error, if a write fails because the host has no space or its storage has an I/O error (`--write-errors pause`), and continue it with `tivisor resume --retry-disks`
- Optionally let the guest give back space of a disk that it does not use any more, for example with `fstrim` (`--disk-with discard,file=FILE`)
- Optionally let the host do more reads and writes of a disk at the same time (`--disk-with io-threads=N,file=FILE`)
- Optionally allocate all RAM before the VM starts, in 2 MiB pages also with the default settings of the host (`--memory-allocation prepared`). Up to 8 threads do it; in a test VM with 16 CPUs, this took about 0.1 seconds for each GiB
- Start with files that another program has already opened: `--disk-with …,fd=N`, `--nic-with mac=MAC,mtu=MTU,fd=N`, and `/dev/fd/N` for the kernel, the initramfs and the firmware
- Refuse an image of the firmware that cannot start in the VM, if the file that `scripts/build-firmware.sh` writes next to it says so (`--firmware-info`)
- **Experimental:** keep the UEFI variables of a VM, such as the boot order, with another process (`--variables-with`, `tivisor-variables`, `tivisor ownership create --variables`, `tivisor ownership set-variables`). There is no way yet to set the keys for Secure Boot, or to save and restore such a VM. `tivisor-variables` has to be built from the source. See [UEFI variables](docs/uefi-variables.md)
- Restart and power off by the guest, and a serial console
- Save a VM to files and restore it, and an optional record that prevents that the same VM runs twice. `tivisor ownership show` prints what it says, and `tivisor saved show` the ID of a saved VM, and which version has saved it
- A management API on a UNIX socket, and commands that use it
- Isolation of the process from the host with seccomp and Landlock, without root
- Units for systemd that run each VM as its own user

**What you have to know:**

- UEFI variables are lost at every restart, except with the experimental `--variables-with`. Secure Boot does not protect the VM.
- Before you install a later version, save the VMs or turn them off. That version can [restore the saved VMs](docs/save-restore.md#updating-tivisor).
- If you limit the number of threads yourself, for example in a container, compare the limit with [what a VM needs](docs/running.md#threads).
- The firmware is not in the archive. `scripts/build-firmware.sh` builds it.
- The [README](README.md) says what is missing and what was tested.
