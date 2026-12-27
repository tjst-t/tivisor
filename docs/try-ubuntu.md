# Trying TiVisor with Ubuntu

`scripts/try-ubuntu.sh` runs the official cloud image of Ubuntu 24.04 with TiVisor, and connects to it with SSH or at its serial console. The VM starts UEFI firmware, which starts the boot loader and the kernel on the disk, as on a real machine. Use it to try TiVisor, not for guests that you do not trust or for data that you cannot lose: TiVisor is new, and so is the isolation of its process from the host.

## Start

You need a host that passes `cargo run -- check`, with access to `/dev/kvm` and `/dev/net/tun`, about 6 GiB of disk space, and these packages (names on Ubuntu):

```sh
sudo apt-get install curl genisoimage iproute2 openssh-client openssl qemu-utils socat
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

Or use its [serial console](#serial-console), which also works without SSH.

The first start downloads about 600 MB from `cloud-images.ubuntu.com` and compares it with the checksums in the script. These come from a release whose signature was verified. The VM and the download are in `.tmp/try-ubuntu`.

**Permissions:** the script needs a new network namespace. If the host does not let normal users create one, as on Ubuntu 24.04, the script says so and uses `sudo` for that and for the tap in it. It does not change the network of the host. TiVisor and SSH run as you, without privileges.

## Use

The user is `ubuntu`, who can use `sudo` without a password. SSH accepts no password, only the key that the script has created for this VM. The script has also created the key of the guest, so SSH verifies it from the first connection. Your `~/.ssh` is neither used nor changed.

- **apt** works as usual while you are logged in, for example `sudo apt-get update` and `sudo apt-get install hello`. The guest has no network connection except to its own namespace, so its apt uses your SSH connection as a proxy. That proxy runs on the host, uses the network of the host, and only connects to port 80 of `archive.ubuntu.com` and `security.ubuntu.com`. If you log in twice, SSH warns that the port of the proxy is in use, and only the first connection provides it.
- **A new kernel** that apt installs is used after a restart. For example, after `sudo apt-get update`, `sudo apt-get install linux-image-virtual` updates the kernel of the image if there is an update, and `sudo apt-get install linux-image-virtual-hwe-24.04` installs a newer series. After `sudo reboot`, `uname -r` shows it. Keep the packages of the first kernel, 6.8.0-155, also if `apt autoremove` suggests to remove them: `start --direct` needs its modules, and also works if a new kernel does not start. Then you can also choose the older one in the [boot menu](#serial-console).
- **Restart** with `sudo reboot`. The VM starts again in the same process. If `ssh` ends with `Connection closed`, the guest was still shutting down, so repeat the command.
- **Power off** with `sudo poweroff`, or with Ctrl-C in the terminal of the VM. The exit code is then 0. Ctrl-Z does not pause the VM. The [README](../README.md#running-a-vm) lists the others.
- **Continue** with `scripts/try-ubuntu.sh start`. The disk keeps its data. It can grow to 10 GiB.
- **Delete** the disk, the keys and the password with `scripts/try-ubuntu.sh remove`. The next start then creates a new VM. The download stays in `.tmp/try-ubuntu/download`, which you can delete too.

## Serial console

```sh
scripts/try-ubuntu.sh console        # while the VM runs, in another terminal than `start`
```

This connects your terminal to the serial port, as with a cable. Press Enter if there is no login prompt. The user is `ubuntu`, and the password is in the file `.tmp/try-ubuntu/console-password`, as the text above the prompt says. It is random, different for each VM, and only for the console. If you change it in the guest, the file stays as it is.

- **To leave,** log out with `exit`, and then press Ctrl+] and then `q`. The VM continues. Without logging out, the next person at the console gets your shell. All other keys go to the guest, also Ctrl+C.
- **After every login,** tell the guest the size of your terminal. Ctrl+] and then `?` shows the command, for example `stty rows 50 cols 200`. Otherwise, lines can appear over others. `export TERM=xterm-256color` adds colors, and the keys Home and End.
- About 30 seconds after the start, Ubuntu can delete the line in which you type or a line of your editor. It is only gone from the screen. Ctrl+L shows it again.
- **To see the boot menu,** run `sudo reboot` at the console, and press an arrow key when the menu appears. It waits 5 seconds. The very first start of a VM does not show it, because the script changes this setting of the image during that start. The terminal needs at least 80x24 characters.
- **If the guest does not react,** restart it from another terminal. What it has not flushed to its disk is lost:

  ```sh
  target/release/tivisor reset --api .tmp/try-ubuntu/api/socket
  ```

- **To start an older kernel, to get a shell of root, or if you have forgotten the password,** follow [the README](../README.md#repairing-a-guest-at-the-serial-console). `PATH` is `.tmp/try-ubuntu/api/socket` there.
- If another terminal still uses the console, `scripts/try-ubuntu.sh console --take-over` closes its connection.
- What you type mostly also appears in the terminal of `start`. The guest can print any text, also one that looks like the prompt of your host, so only type passwords of the guest here. If `tivisor` is killed and your terminal does not show what you type, type `stty sane` and press Ctrl+J, and then run `reset`.

**A VM from an earlier version of this script** has no password, and its boot menu does not wait. If SSH works, log in with `scripts/try-ubuntu.sh ssh` and prepare the VM as in [the README](../README.md#repairing-a-guest-at-the-serial-console), with `sudo passwd ubuntu`. If it does not, create a new VM. A VM that still runs from before the update has no console until you start it again. After an update, also run `cargo build --release`. Run `scripts/build-firmware.sh` again if you want to use the boot menu: with the old firmware, it is too large for most terminals. Everything else works with the old firmware too.

## Without UEFI

`scripts/try-ubuntu.sh start --direct` starts the same disk without the firmware, so you do not have to build it. TiVisor then loads a kernel and an initramfs that the script downloads (about 46 MB more). The guest always runs this kernel, 6.8.0-155, and never one that apt installs. Its modules must still be on the disk. You can choose between the two ways at each start. The serial console works too, but there is no boot menu.

## What does not work

- **UEFI variables are lost at every restart**, although the guest can write them without an error. A boot order that `efibootmgr` sets and keys that `mokutil` enrolls therefore have no effect. If the kernel of the guest crashes, its messages are not kept in the variables (efi-pstore) either. They are only in the serial output. The guest then stops and does not restart. Ctrl-C ends the VM after 30 seconds.
- Secure Boot does not protect the VM. See [the README](../README.md#starting-from-a-disk-with-uefi).
- The guest cannot reach the internet, and other machines cannot reach the guest. To connect a VM to a network, use `tivisor run` with a tap of your own.
- Snaps do not work. The script disables `snapd`, which without a network needs 30 seconds to stop. Automatic updates are off. VMs from earlier versions of this script, before it used UEFI, still run `snapd`. In such a VM, run `sudo systemctl mask --now snapd.service snapd.socket snapd.seeded.service` once, or create a new VM.
- `tivisor save` works as in the [README](../README.md#saving-a-vm), but the script cannot restore the VM. This image has no driver for the VM Generation ID (`vmgenid`), so its kernel does not create new random seeds after a restore. Do not make copies of the VM in this way. You can also pause, restart and end it with the commands of the [README](../README.md#running-a-vm). `PATH` is `.tmp/try-ubuntu/api/socket` there.
- Only one VM at a time can use the script in a working tree.
