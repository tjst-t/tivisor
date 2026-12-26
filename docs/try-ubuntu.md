# Trying TiVisor with Ubuntu

`scripts/try-ubuntu.sh` runs the official cloud image of Ubuntu 24.04 with TiVisor, and logs in to it with SSH. The VM starts UEFI firmware, which starts the boot loader and the kernel on the disk, as on a real machine. Use it to try TiVisor, not for guests that you do not trust or for data that you cannot lose: TiVisor is new, and so is the isolation of its process from the host.

## Start

You need a host that passes `cargo run -- check`, with access to `/dev/kvm` and `/dev/net/tun`, about 6 GiB of disk space, and these packages (names on Ubuntu):

```sh
sudo apt-get install curl genisoimage iproute2 openssh-client qemu-utils socat
```

`qemu-utils` is only used to convert the image to a raw disk. The script that builds the firmware needs other tools, and lists what is missing. Then run this as a normal user:

```sh
cargo build --release
scripts/build-firmware.sh            # downloads about 120 MB and builds for some minutes
scripts/try-ubuntu.sh start          # or: start 4 4096, for 4 vCPUs and 4096 MiB of RAM
```

The firmware must be built only once, and again if a new version of TiVisor changes that script. To try TiVisor without it, see [below](#without-uefi).

This terminal shows the serial output of the VM until its power is off. Log in from another one:

```sh
scripts/try-ubuntu.sh ssh            # waits until the VM is ready, then opens a shell
scripts/try-ubuntu.sh ssh uname -a   # runs one command
```

The first start downloads about 600 MB from `cloud-images.ubuntu.com` and compares it with the checksums in the script. These come from a release whose signature was verified. The VM and the download are in `.tmp/try-ubuntu`.

**Permissions:** the script needs a new network namespace. If the host does not let normal users create one, as on Ubuntu 24.04, the script says so and uses `sudo` for that and for the tap in it. It does not change the network of the host. TiVisor and SSH run as you, without privileges.

## Use

The user is `ubuntu`, who can use `sudo` without a password. No password works, only the key that the script has created for this VM. The script has also created the key of the guest, so SSH verifies it from the first connection. Your `~/.ssh` is neither used nor changed.

- **apt** works as usual while you are logged in, for example `sudo apt-get update` and `sudo apt-get install hello`. The guest has no network connection except to its own namespace, so its apt uses your SSH connection as a proxy. That proxy runs on the host, uses the network of the host, and only connects to port 80 of `archive.ubuntu.com` and `security.ubuntu.com`. If you log in twice, SSH warns that the port of the proxy is in use, and only the first connection provides it.
- **A new kernel** that apt installs is used after a restart. For example, after `sudo apt-get update`, `sudo apt-get install linux-image-virtual` updates the kernel of the image if there is an update, and `sudo apt-get install linux-image-virtual-hwe-24.04` installs a newer series. After `sudo reboot`, `uname -r` shows it. Keep the packages of the first kernel, 6.8.0-155, also if `apt autoremove` suggests to remove them: `start --direct` needs its modules, and is the way to repair the disk if a new kernel does not start.
- **Restart** with `sudo reboot`. The VM starts again in the same process. If `ssh` ends with `Connection closed`, the guest was still shutting down, so repeat the command.
- **Power off** with `sudo poweroff`, or with Ctrl-C in the terminal of the VM. The exit code is then 0. Ctrl-Z does not pause the VM. The [README](../README.md#running-a-vm) lists the others.
- **Continue** with `scripts/try-ubuntu.sh start`. The disk keeps its data. It can grow to 10 GiB.
- **Delete** the disk and the keys with `scripts/try-ubuntu.sh remove`. The next start then creates a new VM. The download stays in `.tmp/try-ubuntu/download`, which you can delete too.

## Without UEFI

`scripts/try-ubuntu.sh start --direct` starts the same disk without the firmware, so you do not have to build it. TiVisor then loads a kernel and an initramfs that the script downloads (about 46 MB more). The guest always runs this kernel, 6.8.0-155, and never one that apt installs. Its modules must still be on the disk. You can choose between the two ways at each start.

## What does not work

- The serial port has no input, so the login prompt there cannot be used. If SSH does not work, there is no other way in.
- **UEFI variables are lost at every restart**, although the guest can write them without an error. A boot order that `efibootmgr` sets and keys that `mokutil` enrolls therefore have no effect. If the kernel of the guest crashes, its messages are not kept in the variables (efi-pstore) either. They are only in the serial output. The guest then stops and does not restart. Ctrl-C ends the VM after 30 seconds.
- Secure Boot does not protect the VM. See [the README](../README.md#starting-from-a-disk-with-uefi).
- The boot loader has no input either, so you cannot choose an older kernel in its menu.
- The guest cannot reach the internet, and other machines cannot reach the guest. To connect a VM to a network, use `tivisor run` with a tap of your own.
- Snaps do not work. The script disables `snapd`, which without a network needs 30 seconds to stop. Automatic updates are off. VMs from earlier versions of this script, before it used UEFI, still run `snapd`. In such a VM, run `sudo systemctl mask --now snapd.service snapd.socket snapd.seeded.service` once, or create a new VM.
- The script does not turn on the management API, so you cannot pause or restart the VM from outside. `tivisor run --api PATH` can do that, see the [README](../README.md). There is no command yet to save a VM.
- Only one VM at a time can use the script in a working tree.
