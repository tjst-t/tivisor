# Trying TiVisor with Ubuntu

The commands on this page that begin with `tivisor` need it in the `PATH`, see [the README](../README.md#get-tivisor). The scripts find it themselves.

`scripts/try-ubuntu.sh` runs the official cloud image of Ubuntu 24.04 with TiVisor, and connects to it with SSH or at its serial console. The VM starts UEFI firmware, which starts the boot loader and the kernel on the disk, as on a real machine. Use it to try TiVisor, not for guests that you do not trust or for data that you cannot lose: TiVisor is new, and so is the isolation of its process from the host.

## Start

You need:

- a host with Linux 6.12 or newer, an Intel CPU, and access to `/dev/kvm` and `/dev/net/tun`. **The standard kernel of Ubuntu 24.04 is too old.** [The README](../README.md#what-you-need) tells how to get a newer one, and how to get access.
- TiVisor, [built from its source](../README.md#get-tivisor), or the extracted archive of a release. Run all commands in its directory.
- 6 GiB of disk space, 2 GiB of free memory for the VM, and about 10 minutes, mostly for the firmware. The disk of the VM can grow to 10 GiB, and a saved VM needs up to the size of its RAM.
- these packages (names on Debian and Ubuntu). The second line is only for building the firmware:

  ```sh
  sudo apt-get install curl genisoimage iproute2 openssh-client openssl qemu-utils socat
  sudo apt-get install build-essential git acpica-tools nasm python3 uuid-dev
  ```

Then run this as a normal user. The script checks the host first, and tells what is missing:

```sh
scripts/build-firmware.sh            # downloads about 120 MB and builds for some minutes
scripts/try-ubuntu.sh start          # 2 vCPUs and 2048 MiB of RAM. For others: start 4 4096
```

The firmware must be built only once. If you run the script again, it only builds when a new version of TiVisor needs another image. A warning that it is not identical to the tested image is normal with other versions of the tools. To try TiVisor without the firmware, see [below](#without-uefi).

This terminal shows the serial output of the VM until its power is off. When the text of the VM appears, log in from another one:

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
- **Power off** with `sudo poweroff`, or with Ctrl-C in the terminal of the VM. The exit code is then 0, or 130 if Ubuntu has not turned the power off after 30 seconds. [This page](running.md#exit-codes) lists the others. Ctrl-Z does not pause the VM.
- **Pause, reset and more:** use [the commands for a running VM](management-api.md). `PATH` is `.tmp/try-ubuntu/api/socket` there.
- **Continue** with `scripts/try-ubuntu.sh start`. The disk keeps its data. It can grow to 10 GiB.
- **Delete** the disk, the keys, the password and the saved data with `scripts/try-ubuntu.sh remove`. The next start then creates a new VM. The download stays in `.tmp/try-ubuntu/download`, which you can delete too.

## Save and restore

This stores the running VM with everything in its memory, and ends it. Run it in another terminal than `start`:

```sh
scripts/try-ubuntu.sh save
```

This continues the VM, with all programs as they were. It needs a terminal of its own, like `start`:

```sh
scripts/try-ubuntu.sh restore
```

After that, `ssh`, `console` and `save` work as before. Your old SSH connections are gone, so log in again.

- **`start` refuses while there is a saved VM,** because the guest would change the disk, and the saved memory would not match it any more. `restore` uses the saved data only once. While the VM runs, they are in `.tmp/try-ubuntu/restored`, and the script deletes them when the guest has turned its power off.
- The files are in `.tmp/try-ubuntu/saved`, and can need as much space as the RAM. They contain everything in the memory of the guest, also keys and passwords.
- The clock of the guest continues with the time of the save, and it has no network to correct it. This sets it, if you need the right time: `scripts/try-ubuntu.sh ssh sudo date -s @$(date +%s)`
- Do not make copies of the VM in this way. This image has no driver for the VM Generation ID (`vmgenid`), so its kernel does not create new random seeds after a restore.
- **If something ends a restored VM in another way,** for example a crash, `restored` stays until the next `start` or `restore`. It then gets the name `failed-restore-` with the time. Delete it, unless you are sure that the guest did not run: then it is the only copy of what the VM had in its memory. Otherwise it is useless.
- To use `tivisor save` and `tivisor restore` yourself, first read [their page](save-restore.md).

### If a save fails

The message says what the VM does now. If files stay in `.tmp/try-ubuntu/saving`, they can be the only copy of what the VM had in its memory. `start` therefore refuses while they exist.

- **If the VM is still there,** save it again with `scripts/try-ubuntu.sh save`, or let it continue with `tivisor resume --api .tmp/try-ubuntu/api/socket` if it is paused. If it continues, the files are useless, so delete `.tmp/try-ubuntu/saving`. A new save gives the old files the name `failed-save-` with the time. Delete them when it has succeeded.
- **If the VM has ended, and the message of the save says that it has done nothing since then,** or if it only says that the VM ends, without an error, or if the command `tivisor terminate` in its last line has succeeded, you can still use the files. If they end with `.partial`, first give them their names, as [this page](save-restore.md#saving-a-vm) describes. Then run `mv -nT .tmp/try-ubuntu/saving .tmp/try-ubuntu/saved` and `scripts/try-ubuntu.sh restore`.
- **In all other cases,** delete `.tmp/try-ubuntu/saving` and run `start`. The VM starts from its disk, as after a power failure.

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
  tivisor reset --api .tmp/try-ubuntu/api/socket
  ```

- **To start an older kernel, to get a shell of root, or if you have forgotten the password,** follow [this page](serial-console.md#repairing-a-guest-at-the-serial-console). `PATH` is `.tmp/try-ubuntu/api/socket` there.
- If another terminal still uses the console, `scripts/try-ubuntu.sh console --take-over` closes its connection.
- What you type mostly also appears in the terminal of `start`. The guest can print any text, also one that looks like the prompt of your host, so only type passwords of the guest here. If `tivisor` is killed and your terminal does not show what you type, type `stty sane` and press Ctrl+J, and then run `reset`.

**A VM from an earlier version of this script** has no password, and its boot menu does not wait. If SSH works, log in with `scripts/try-ubuntu.sh ssh` and prepare the VM as on [this page](serial-console.md#repairing-a-guest-at-the-serial-console), with `sudo passwd ubuntu`. If it does not, create a new VM. A VM that still runs from before the update has no console until you start it again. After an update, also run `cargo build --release`. Run `scripts/build-firmware.sh` again if you want to use the boot menu: with the old firmware, it is too large for most terminals. Everything else works with the old firmware too.

## Without UEFI

`scripts/try-ubuntu.sh start --direct` starts the same disk without the firmware, so you do not have to build it. TiVisor then loads a kernel and an initramfs that the script downloads (about 46 MB more). The guest always runs this kernel, 6.8.0-155, and never one that apt installs. Its modules must still be on the disk. You can choose between the two ways at each start. The serial console works too, but there is no boot menu.

## What does not work

- **UEFI variables are lost at every restart**, although the guest can write them without an error. A boot order that `efibootmgr` sets and keys that `mokutil` enrolls therefore have no effect. If the kernel of the guest crashes, its messages are not kept in the variables (efi-pstore) either. They are only in the serial output. The guest then stops and does not restart. Ctrl-C ends the VM after 30 seconds.
- Secure Boot does not protect the VM. See [this page](uefi.md).
- The guest cannot reach the internet, and other machines cannot reach the guest. To connect a VM to a network, use `tivisor run` with a tap of your own.
- Snaps do not work. The script disables `snapd`, which without a network needs 30 seconds to stop. Automatic updates are off. VMs from earlier versions of this script, before it used UEFI, still run `snapd`. In such a VM, run `sudo systemctl mask --now snapd.service snapd.socket snapd.seeded.service` once, or create a new VM.
- Only one VM at a time can use the script in a working tree.
