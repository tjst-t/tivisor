# Serial console

The commands on this page need `tivisor` in the `PATH`, see [the README](../README.md#get-tivisor).

## Using the console

`tivisor console --api PATH` connects your terminal to the serial port of a running VM. It first shows up to 8 KiB of what the guest has printed before. The guest gets every key, also Ctrl+C, except for Ctrl+] and the key after it:

- `Ctrl+]` and then `q` leaves the console. The VM continues. **A login in the guest stays open, and the next person at the console gets it, so log out before you leave.** `Ctrl+]` twice sends `Ctrl+]` to the guest, and `Ctrl+]` and then `?` shows a help. Many keyboards send the same with Ctrl+5.
- Only one client can use the console. `--take-over` closes the connection of another one. With `--instance ID`, it only connects to the process that `tivisor status` has shown with this ID.
- The connection stays while the VM is paused and when it restarts. When the VM ends, the command ends with 0. It ends with 1 if somebody else takes over the console, and with 4 if nobody can tell what has happened to the VM, for example because its process was killed. **If the host does not support Landlock, it mostly also ends with 4 when the VM has ended normally,** because the socket stays there. The exit code of `tivisor run` tells how the VM has ended.
- The guest does not know the size of your terminal, and mostly assumes 80x24 characters. The help shows a command for the guest that sets it, such as `stty rows 50 cols 200`. **Run it after every login.** Without it, lines can appear over others in a larger terminal, for example after an editor. The guest mostly also assumes a simple terminal (`TERM=vt220`). `export TERM=xterm-256color` adds colors, and the keys Home and End.
- To repair a guest that does not start or that you cannot log in to, see [below](#repairing-a-guest-at-the-serial-console).
- The guest cannot send everything to your terminal: only what editors, menus and shells need for their display. The rest is dropped, for example access to the clipboard, titles, and questions to the terminal. The mouse does not work. **But the guest can print any text anywhere, also a message that looks like one of `tivisor`, or the prompt of your host.** You have only left the console if you have pressed the keys for it. So never type a password for something else because the guest seems to ask for it.
- What you type mostly appears in the output of the guest, so it is also in the standard output of `tivisor run`, and in logs of it.
- If the guest does not read, up to 1 MiB of input waits. What comes after that is dropped, and a warning says so. If the terminal is slow, old output of the guest is dropped, and a line says how much. The VM never waits.
- If `tivisor console` is killed with SIGKILL, your terminal can stay in a state in which it does not show what you type. Then type `stty sane` and press Ctrl+J instead of Enter. If the text still looks wrong, run `reset`.

## Repairing a guest at the serial console

The console works without a network and before the operating system has started. So you can choose another kernel, change the arguments of the kernel, and get a shell. This needs a VM with `--firmware` and `--api`, and a boot loader that uses the console of the firmware or the serial port. All of this was tested with the cloud image of Ubuntu 24.04, but not with other systems. `scripts/console-tests.py` repeats most of it.

**Prepare the guest before you need this:**

- The boot menu must wait for a key. In the cloud images of Ubuntu it does not, and there is no reliable way to open it then: holding Esc during the start mostly did not work. To change that, run this in the guest:

  ```sh
  printf 'GRUB_TIMEOUT_STYLE=menu\nGRUB_TIMEOUT=5\nGRUB_RECORDFAIL_TIMEOUT=5\n' |
      sudo tee /etc/default/grub.d/90-console.cfg
  sudo update-grub
  ```

- Cloud images have no password, so nobody can log in at the console. Set one with `sudo passwd USER`. This does not turn on passwords for SSH.

**Open the boot menu:**

1. Run `tivisor console --api PATH`, in a terminal with at least 80x24 characters.
2. Restart the guest, with `sudo reboot` at the console. If it does not react any more, run `tivisor reset --api PATH` in another terminal, but everything is then lost that it has not flushed to its disks. The console stays connected.
3. When the menu appears, press an arrow key within 5 seconds. This stops the countdown. **Do not press Esc:** before the menu, it can open the one of the firmware, and in the menu, it leaves for the prompt `grub>`. To come back from there, type `normal` and press Enter.

**In the menu:**

- **To start an older kernel,** choose `Advanced options for Ubuntu`, press Enter, and choose the kernel.
- **To change the arguments of the kernel** for this start only, press `e`. Go down to the line that begins with `linux`, press Ctrl+E for its end, type a space and the argument, and press Ctrl+X to start.
  - `systemd.unit=rescue.target` starts only the most important services. Press Enter for a shell of root. `exit` continues with the normal start.
  - `init=/bin/bash` starts a shell of root and nothing else, for example if you have forgotten the password. Run `mount -o remount,rw /`, then `passwd USER`, and then `sync` and `mount -o remount,ro /`. At the end, restart the guest with `tivisor reset --api PATH`.
- The firmware and the boot loader only know the arrow keys, Backspace, Enter, Esc and keys with Ctrl: Ctrl+A and Ctrl+E for the start and the end of the line, and Ctrl+D to delete. **Home, End, Delete and the function keys act like Esc, so the editor of the boot loader closes and your changes are lost.**
- The command `exit` of the boot loader and the entry `UEFI Firmware Settings` do not lead to the firmware. After `exit`, the VM hangs until you reset it.

**At the end,** log out before you leave the console with Ctrl+] and then `q`. Everybody who can use the console can get a shell of root in these ways, without a password. So it is as important to protect the socket as the disk.
