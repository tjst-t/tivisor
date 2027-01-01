# TiVisor

TiVisor is a secure, lightweight VMM for x86 IaaS, built on KVM. One process runs one virtual machine, like QEMU does, but with far fewer devices and features. It is written in Rust.

> **TiVisor is new. Use it to try it, not for guests that you do not trust or for data that you cannot lose.** Later versions can still change the arguments and the management API. [They can restore what the version before them has saved](docs/save-restore.md#updating-tivisor).

## What works, and what does not

| Works | Does not work yet |
|---|---|
| Linux guests that start from a disk with UEFI, or from a kernel file | Windows, and disks that need a BIOS |
| Up to 255 vCPUs | Secure Boot, TPM, and UEFI variables that stay after a restart (only [experimental](docs/uefi-variables.md)) |
| Raw disk images, block devices, and network interfaces (virtio) | qcow2 and other image formats, CD-ROM, and adding or removing devices while the VM runs |
| Serial console | Screen, keyboard and VNC |
| Save a VM to files, and restore it | Live migration |
| Isolation from the host with seccomp and Landlock, without root | GPUs and other devices of the host (VFIO) |
| A management API for each VM, and examples for systemd | A daemon that manages all VMs of a host, and libvirt |

Most of the right column is planned, some of it for much later. [The scope](docs/spec/00-scope.md) (Japanese) has the details.

## What you need

- **Linux 6.12 or newer on the host.** The standard kernel of Ubuntu 24.04 is 6.8, so TiVisor does not start with it. Install the newer kernel of Ubuntu with `sudo apt-get install linux-generic-hwe-24.04`, and restart the host. Debian 13 has a new enough kernel.
- **An Intel CPU with virtualization (VT-x).** AMD CPUs were not tested. In a VM, you need nested virtualization.
- **Access to `/dev/kvm`.** On most systems, your user must be in the group `kvm`: run `sudo usermod -aG kvm "$USER"`, log out and log in again.
- **Memory and disk space:** 2 GiB of free memory and 6 GiB of disk space are enough to build TiVisor and its firmware, and to try it with Ubuntu.
- A file system with direct I/O in units of 512 bytes for the disks of the guests, such as ext4 on most disks. Disks with native 4K sectors do not work.
- **Rust and a C compiler** to build it, see below.

## What was tested

| | Tested |
|---|---|
| Physical host | One machine: Linux 7.0 (Ubuntu) on an Intel Xeon Gold 6254 |
| Hosts that were VMs themselves | Linux 6.12 and 6.18, see [the results](docs/spec/01-vm-execution/05-host-kernels.md) (Japanese) |
| Guests | The cloud images of Ubuntu 24.04, Debian 13 and Rocky Linux 10: login with SSH, restarts and a new kernel. Most other tests use Ubuntu 24.04, its kernel, or small test programs |

## Get TiVisor

On Debian and Ubuntu, this installs what the build needs. The [installer of Rust](https://rustup.rs) runs as your user, and `rust-toolchain.toml` in this repository selects the version of Rust, about 700 MB:

```sh
sudo apt-get update
sudo apt-get install build-essential curl git
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain none
. "$HOME/.cargo/env"
```

Then get the source, and build it in about a minute:

```sh
git clone https://github.com/tjst-t/tivisor.git
cd tivisor
cargo build --release
export PATH="$PWD/target/release:$PATH"   # in each new terminal
tivisor check
```

`tivisor check` lists what the host must have. If something is missing, it ends with an error that tells what. The variable `PATH` is only for the commands in this documentation. `sudo install -m 755 target/release/tivisor /usr/local/bin/tivisor` makes the command available to everybody instead.

**With the archive of a [release](https://github.com/tjst-t/tivisor/releases),** you need neither Rust nor `cargo`, but a system with glibc 2.34 or newer. It was tested with Ubuntu 24.04 (glibc 2.39) and Debian 13, and not with older ones. Put the archive and `SHA256SUMS` in one directory, and run this there:

```sh
sha256sum --check SHA256SUMS
tar -xzf tivisor-*-x86_64-linux-gnu.tar.gz
cd tivisor-*-x86_64-linux-gnu
export PATH="$PWD/bin:$PATH"             # in each new terminal
tivisor check
```

## Try it

**[Try TiVisor with Ubuntu](docs/try-ubuntu.md).** A script downloads the official cloud image, starts it, and logs in with SSH or at the serial console. It also saves and restores the VM. This takes about 10 minutes, mostly for building the firmware.

## Documentation

| Page | For |
|---|---|
| [Try it with Ubuntu](docs/try-ubuntu.md) | A first VM, with one script |
| [Running a VM](docs/running.md) | The arguments of `tivisor run`: disks, network, RAM, isolation, signals, exit codes |
| [Starting from a disk with UEFI](docs/uefi.md) | The firmware, the boot order, and what is missing |
| [Serial console](docs/serial-console.md) | Using the console, and repairing a guest with it |
| [Saving and restoring a VM](docs/save-restore.md) | **Read this before you save a VM that matters.** Also how to prevent that a VM runs twice |
| [Management API](docs/management-api.md) | Status, events, pause, restart, and the socket for other programs |
| [VMs as services of systemd](docs/systemd.md) | A user, limits and a service for each VM |
| [Starting the VMM as a user of its own](docs/launcher.md) | **Experimental:** more isolation, for programs that start VMs as root |
| [Changelog](CHANGELOG.md) | What each version changes |
| [Security](SECURITY.md) | How to report a vulnerability, and what TiVisor protects |
| [Tests](docs/testing.md), [releases](docs/releasing.md) | For developers |

## Design

The goal is a small VMM for IaaS that also supports Windows Server, Windows 11 with Secure Boot and TPM 2.0, and existing BIOS images. To keep it small, there will be no emulation of SMM, and UEFI variables will be managed outside the guest.

The design comes from studying what existing VMMs do, and implementing only the essential parts again. No code is copied from them. The [specification](docs/spec/) and the [plan](https://github.com/tjst-t/tivisor/blob/main/docs/plan/index.html) are in Japanese:

| Area | Documents |
|---|---|
| Scope of the product and of each release | [`00-scope.md`](docs/spec/00-scope.md) |
| vCPUs, memory, interrupts, time, saved VMs | [`01-vm-execution/`](docs/spec/01-vm-execution/) |
| Management API | [`02-management-api/`](docs/spec/02-management-api/) |
| Firmware and boot | [`03-firmware-boot/`](docs/spec/03-firmware-boot/) |
| PCI Express, virtio, serial port | [`04-devices/`](docs/spec/04-devices/) |
| Isolation of the process, and what it protects | [`05-isolation/`](docs/spec/05-isolation/) |
| Live migration (proposal, not implemented) | [`07-migration/`](docs/spec/07-migration/) |

The name combines Ti (titanium, strong and light) with *hypervisor*. It is unrelated to the ARM research hypervisor "T-Visor".

## License

Apache-2.0. See [`LICENSE`](LICENSE).
