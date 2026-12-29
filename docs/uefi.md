# Starting from a disk with UEFI

The commands on this page need `tivisor` in the `PATH`, see [the README](../README.md#get-tivisor).

With `--firmware` instead of `--kernel`, the VM starts UEFI firmware, which starts the boot loader of a disk. The boot loader chooses the kernel, so it can be one that the guest has installed. The firmware is OVMF, a part of [EDK II](https://github.com/tianocore/edk2). This builds it from the official source, in a fixed version and with fixed options, and stores it as `.tmp/firmware/OVMF.fd`:

```sh
scripts/build-firmware.sh      # downloads about 120 MB, builds for some minutes in /var/tmp
```

The script lists missing tools, and warns if the result is not the image that was tested. Its comments explain the options. The image has `SECURE_BOOT_ENABLE`, but **this does not protect a VM with Secure Boot**: the image contains no keys, so it also starts programs without a signature. This project does not distribute the image or the source. EDK II has the license BSD-2-Clause-Patent, and the image also contains software with other licenses, such as OpenSSL (Apache-2.0). If you give the image to others, you must include the licenses of all these parts. They are in the source of EDK II and of its submodules.

Next to the image, the script writes `OVMF.fd.info`, which says how the image was built, and its SHA-256. TiVisor reads this file to notice that the wrong image was chosen, so copy both files together. If the path of the image is a symbolic link, the file can be next to the link or next to the image itself. If the file is missing, the VM starts as well. If it is damaged or about another image, the VM starts with a warning. If the image is one of the other kind below, TiVisor refuses to start. `--firmware-info FILE` names the file if it has another name or place. It is also necessary for an image that comes from a descriptor (`--firmware /dev/fd/N`), because TiVisor does not know the name of that image and otherwise checks nothing. **The file does not protect the image:** the file has no signature, and whoever can change the image can change this file too. If others can write to the directory of the image, they can change what your VMs start.

`scripts/build-firmware.sh variables` builds another image, `OVMF-variables.fd`, for VMs that keep their UEFI variables. This is **experimental**: there is no way yet to set the keys for Secure Boot, or to save and restore such a VM. [UEFI variables](uefi-variables.md) has the steps. Without `--variables-with`, `tivisor run` refuses this image because of the file with `.info` at the end. Without that file, the VM would show nothing, and use one CPU all the time until you end it. The rest of this page is about VMs without `--variables-with`.

This example starts a cloud image that was converted to a raw disk (`qemu-img convert -O raw`):

```sh
tivisor run \
    --firmware .tmp/firmware/OVMF.fd \
    --disk disk.raw --read-only-disk seed.iso \
    --cpus 2 --memory-mib 2048
```

With a network interface (`--nic`), this was tested with the cloud images of Ubuntu 24.04, Debian 13 and Rocky Linux 10, whose settings came from a NoCloud ISO (`seed.iso`): login with SSH, repeated restarts, and a restart with a new kernel that was installed in the guest.

- **UEFI variables are lost at every restart,** except with the experimental `--variables-with`. The guest can write them, and that seems to succeed: it can also read them again. But they are only in its RAM. This affects a boot order or a next boot that `efibootmgr` sets, and keys that are enrolled with `mokutil`. TiVisor cannot see that the guest writes them, so there is no warning.
- **Secure Boot does not protect the VM.** The guest sees it as disabled and in the setup mode. Keys that the guest enrolls are lost at the next restart too.
- **Boot order:** the firmware tries the disks in the order of the command line. On each one, it looks only for `\EFI\BOOT\BOOTX64.EFI`, as on removable media, because there are no variables that name another file. Cloud images usually have this file. The firmware does not boot from the network.
- **If no disk has a boot loader,** the firmware prints `No bootable option or device was found` and waits for a key. With `tivisor console`, you can press one, and use the menus of the firmware with the arrow keys, Enter and Esc. The VM does not end by itself. The firmware does not react to the power button either, so after SIGINT or SIGTERM the VM ends after 30 seconds if there is a disk that the guest can write to, and at once otherwise.
- `--initramfs` and `--cmdline` cannot be used, because the boot loader decides about both. The guest shows messages on the serial port only if its own settings say so, as in cloud images.
- The VM needs at least 256 MiB of RAM and one disk, and can have 29 disks and network interfaces together.
