# Trying TiVisor with Ubuntu

`scripts/try-ubuntu.sh` runs the official cloud image of Ubuntu 24.04 with TiVisor, and logs in to it with SSH. Use it to try TiVisor, not for guests that you do not trust or for data that you cannot lose: TiVisor is new, and so is the isolation of its process from the host.

## Start

You need a host that passes `cargo run -- check`, with access to `/dev/kvm` and `/dev/net/tun`, about 4 GiB of disk space, and these packages (names on Ubuntu):

```sh
sudo apt-get install curl genisoimage iproute2 openssh-client qemu-utils socat
```

`qemu-utils` is only used to convert the image to a raw disk. Then run this as a normal user:

```sh
cargo build --release
scripts/try-ubuntu.sh start          # or: start 4 4096, for 4 vCPUs and 4096 MiB of RAM
```

This terminal shows the serial output of the VM until its power is off. Log in from another one:

```sh
scripts/try-ubuntu.sh ssh            # waits until the VM is ready, then opens a shell
scripts/try-ubuntu.sh ssh uname -a   # runs one command
```

The first start downloads about 650 MB from `cloud-images.ubuntu.com` and compares it with the checksums in the script. These come from a release whose signature was verified. Everything is in `.tmp/try-ubuntu`.

**Permissions:** the script needs a new network namespace. If the host does not let normal users create one, as on Ubuntu 24.04, the script says so and uses `sudo` for that and for the tap in it. It does not change the network of the host. TiVisor and SSH run as you, without privileges.

## Use

The user is `ubuntu`, who can use `sudo` without a password. No password works, only the key that the script has created for this VM. The script has also created the key of the guest, so SSH verifies it from the first connection. Your `~/.ssh` is neither used nor changed.

- **apt** works as usual while you are logged in, for example `sudo apt-get update` and `sudo apt-get install hello`. The guest has no network connection except to its own namespace, so its apt uses your SSH connection as a proxy. That proxy runs on the host, uses the network of the host, and only connects to port 80 of `archive.ubuntu.com` and `security.ubuntu.com`. If you log in twice, SSH warns that the port of the proxy is in use, and only the first connection provides it.
- **Restart** with `sudo reboot`. The VM starts again in the same process. If `ssh` ends with `Connection closed`, the guest was still shutting down, so repeat the command.
- **Power off** with `sudo poweroff`, or with Ctrl-C in the terminal of the VM. The exit code is then 0. Ctrl-Z does not pause the VM. The [README](../README.md#running-a-vm) lists the others.
- **Continue** with `scripts/try-ubuntu.sh start`. The disk keeps its data. It can grow to 10 GiB.
- **Delete** the disk and the keys with `scripts/try-ubuntu.sh remove`. The next start then creates a new VM. The download stays in `.tmp/try-ubuntu/download`, which you can delete too.

## What does not work

- The serial port has no input, so the login prompt there cannot be used. If SSH does not work, there is no other way in.
- The VM does not start with UEFI or the boot loader of the disk. TiVisor loads the kernel and initramfs from the download. A new kernel that apt installs in the guest is therefore never used. Do not remove the packages of the running kernel, because its modules are on the disk.
- The guest cannot reach the internet, and other machines cannot reach the guest. To connect a VM to a network, use `tivisor run` with a tap of your own.
- Snaps do not work. The script disables `snapd`, which without a network needs 30 seconds to stop. Automatic updates are off.
- There is no command to pause, save or change a running VM.
- Only one VM at a time can use the script in a working tree.
