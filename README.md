# TiVisor

TiVisor is a secure, lightweight VMM for x86 IaaS, built on KVM.

> **Status: early development.** The specification and design are written, and the implementation is in progress. The command `tivisor run` starts a Linux kernel directly, or UEFI firmware that boots from a disk, on up to 255 vCPUs, with raw disks and network interfaces, and shows the serial output. `tivisor console` connects a terminal to the serial port. The guest can restart and turn the power off. `tivisor save` stores a VM in files, and `tivisor restore` continues it. The management API can show the status and the events, pause, restart and save the VM, press its power button, and end it. UEFI variables and Secure Boot do not work as on a real machine ([details](#starting-from-a-disk-with-uefi)). The process isolates itself from the host, but this is new and was only tested on one host, so do not use it for guests that you do not trust.
>
> **To try it with Ubuntu, with SSH or at the serial console, see [`docs/try-ubuntu.md`](docs/try-ubuntu.md).**

The name combines Ti (titanium — strong and light) with *hypervisor*. It is unrelated to the ARM research hypervisor "T-Visor".

## Goals

- **x86-64 VMs for IaaS**, with the legacy device support real guest OSes need: ACPI-based Linux and Windows Server, and Windows 11 with Secure Boot and TPM 2.0.
- **Secure and small.** No SMM emulation; UEFI variables are managed outside the guest; a minimal, auditable device model.
- **Modern.** Written in Rust, directly on KVM (`kvm-ioctls`, `kvm-bindings`). Host Linux 6.12 or newer. So far, only Linux 7.0 on an Intel CPU was tested on a physical host. Linux 6.12 and 6.18 were tested in nested VMs, see [the results](docs/spec/01-vm-execution/05-host-kernels.md) (Japanese). AMD CPUs were not tested.

## Design

The design is derived by studying existing VMMs to document their behaviour, separating what is essential from what is merely incidental, and re-implementing only the essential parts. No code is copied from existing VMMs.

The specification lives in [`docs/spec/`](docs/spec/):

| Area | Document |
|---|---|
| Overall scope | `00-scope.md` |
| VM execution (vCPU, memory, interrupts, time) | `01-vm-execution/` |
| Management API | `02-management-api/` |
| Firmware and boot integrity | `03-firmware-boot/` |
| PCI Express, MSI-X, virtio | `04-devices/` |
| Process isolation | `05-isolation/` |

## Roadmap

1. **VM execution** — a minimal VMM that creates a vCPU and memory with KVM and boots a Linux kernel to serial output, then interrupts, timers, and the device basics.
2. **Firmware and boot** — UEFI (OVMF) without SMM, host-managed variables, Secure Boot, TPM 2.0.
3. **Devices, storage, networking**, then the management API and the host daemon.

See [`docs/plan/index.html`](docs/plan/index.html) for the implementation plan (Japanese).

## Running a VM

[`docs/try-ubuntu.md`](docs/try-ubuntu.md) explains how to run Ubuntu with one script, and log in with SSH or at the serial console. This section describes `tivisor run` itself.

You need a host that passes `cargo run -- check`, with access to `/dev/kvm`. This example uses the kernel of the tests and a small initramfs with a static [BusyBox](https://busybox.net/) (`busybox-static` on Ubuntu):

```sh
scripts/fetch-test-kernel.sh   # needs curl and dpkg-deb, stores the kernel in .tmp/
cargo build --release

mkdir -p .tmp/example
cp "$(command -v busybox)" .tmp/example/busybox
cat > .tmp/example/init <<'EOF'
#!/busybox sh
/busybox echo "Hello from the guest"
/busybox poweroff -f
EOF
chmod +x .tmp/example/init
(cd .tmp/example && find . | cpio --quiet -o -H newc | gzip) > .tmp/example.cpio.gz

target/release/tivisor run \
    --kernel .tmp/test-kernel/vmlinuz \
    --initramfs .tmp/example.cpio.gz \
    --cmdline "console=ttyS0 panic=-1" \
    --cpus 2 --memory-mib 256
```

The guest only shows messages if the command line of the kernel contains `console=ttyS0`. With `panic=-1`, the kernel restarts the VM after a panic instead of waiting forever. The arguments can still change; `tivisor help` lists them.

| Exit code | Meaning |
|---|---|
| 0 | The guest turned the power off, also after a signal has asked it to do that (see below), or `tivisor terminate` ended the VM |
| 1 | The VM could not start, for example because a file is not a kernel. For `tivisor restore`, see [below](#restoring-a-saved-vm) |
| 2 | The command line of `tivisor` is wrong |
| 3 | The VM started, but could not continue. Also if a thread of a vCPU or the main thread panicked, which is a defect of `tivisor` itself |
| 5 | `tivisor terminate` ended the VM during a save, after a save that has failed, or while a write to a disk still waited (`--write-errors pause`). The newest state of the guest can then be lost. After a failed save, this only counts until a save has succeeded, `tivisor resume` has succeeded or the VM was reset |
| 134 | `tivisor` ended itself with the signal SIGABRT, because it could not continue after a panic |
| 130, 143 | SIGINT or SIGTERM ended the VM |
| 159 | The host ended `tivisor` with the signal SIGSYS, because it made a forbidden system call (see below) |

- **Isolation:** before the VM starts, `tivisor run` gives up everything that it does not need any more. From then on, it cannot open or create files, start programs, or create sockets, not even if a guest finds a bug and takes over the process. This needs no root and no configuration. The memory of the process is also hidden from other programs of the same user, so a debugger cannot attach to it, and it leaves no core dump.
  - **Exit code 159:** the process may only make the system calls that TiVisor needs (seccomp), and each thread only some of them. A forbidden one is a bug of TiVisor, or an attack. The host then ends the process with the signal SIGSYS, without a message of TiVisor. A shell shows the exit code 159. If the host has an audit log, it contains the name of the thread (for example `vcpu-0`, `virtio` or `disk`) and the number of the system call. Please report such an end. Until there is a new version, `--isolation off` can help.
  - `--isolation off` turns most of this off, to find the reason of a problem. A warning appears each time. The threads that handle the data of devices and of the management API still have their lists of system calls. Do not use it with guests that you do not trust.
  - `tivisor check` shows whether the host supports this. Without seccomp, the VM does not start. Without Landlock, a warning appears and the VM starts. The list of system calls still keeps it from opening files, but the socket of `--api` stays there at the end.
  - Do not run `tivisor` as root. It is not necessary. If it runs as root anyway, for example in a container, a warning appears, and it gives up the privileges of root after it has opened its files (this was tested in containers, and as the real root of a virtual machine with Linux 6.12). But the files of root stay its own.
  - All VMs of one user can reach the same files until they have started. For guests that do not trust each other, use a different user for each VM, and limit their CPU time and memory, for example [with systemd](#running-vms-as-services-of-systemd).
  - **Containers:** `tivisor run` works in a container with all of this, if the container gets `/dev/kvm`. As a normal user with Docker, for example: `--device /dev/kvm --user 1000:1000 --group-add "$(stat -c %g /dev/kvm)"`. The options `--cap-drop ALL`, `--security-opt no-new-privileges` and `--read-only` are possible too. **Give the container more time to stop,** for example `--stop-timeout 90`: `docker stop` kills it after 10 seconds by default, but a guest that can write to a disk has 30 seconds to turn its power off. With an [ownership record](#preventing-that-a-vm-runs-twice), also give it the machine ID of the host with `--volume /etc/machine-id:/etc/machine-id:ro`, and keep the record in a directory of the host. Without this file or with an empty one, `tivisor` refuses the record. **With a machine ID from the image, containers on different hosts look like the same host, so the record does not notice that the VM may run on the other one.** This was tested with Docker 26 and Podman 5 on Debian 13, but not with network interfaces.
- **Signals:** SIGINT (Ctrl-C) and SIGTERM end the VM. If the guest can write to a disk, the first signal presses its power button and waits up to 30 seconds, and the exit code is 0 if the guest turns its power off. If the guest has not enabled the button yet or restarts, the button is pressed as soon as that is possible. A guest that enables it but does not react, for example because no program waits for it yet, is not asked again. After the 30 seconds, or with the next signal, the VM ends without the guest. The same signal within a second after the first one is ignored, because some programs send it twice, for example `timeout`. This does not apply to a VM that ends at once anyway. Everything is then lost that the guest has not flushed to its disks, as with a power failure. A guest without a writable disk is not asked, and ends at once. So does a paused VM, because its guest cannot react: use `tivisor resume` first if the guest shall save its data. A signal while the process already ends makes it exit without waiting any longer for the VM or for the reader of the output. Only with [`--ownership`](#preventing-that-a-vm-runs-twice), it still waits up to 5 seconds, so that the record can say how the VM has ended. The exit code is then still the result of the VM, if there is one, and the reason of a failure still appears if somebody reads it within a second. If a part of the VM fails only after the guest has turned the power off, the exit code is 3, or 0 if a signal ended the process before.
- **End through the management API:** `tivisor terminate --api PATH` ends the VM at once, like a power failure, and does not ask the guest. The exit code of `tivisor run` is then 0, or 5 as in the table above, and the message `the VM was ended through the API` appears. If the VM ends already for another reason, for example after a signal, the exit code belongs to that reason. The command does not wait for the end of the process. With `--instance ID`, it only ends the process that `tivisor status` has shown with this ID, and not another one that uses the same path by now.
- **Time until the end:** after the first signal, the process ends within about 74 seconds, or 44 seconds if the guest cannot write to a disk. After `tivisor terminate`, it ends within about 44 seconds, also if the guest can write to a disk. The limit consists of 30 seconds for the guest, 32 seconds for the threads of the VM, up to 10 seconds for the reader of the serial port, and 2 seconds for the reader of the messages. With [`--ownership`](#preventing-that-a-vm-runs-twice), add 5 seconds. Give a service manager more time than that before it kills the process, for example `TimeoutStopSec=90` for systemd. This does not include the time that the host needs to free the RAM and to end the system calls for the disks that it has begun. These transfer at most 4 MiB each, but storage that does not answer can delay the end without a limit. With `RUST_BACKTRACE`, a panic can take 10 seconds more.
- **Devices:** the VM has a serial port, a virtio-rng for random numbers, and the disks and network interfaces of the command line.
- **Disks:** `--disk FILE` and `--read-only-disk FILE` add a virtio-blk disk each, in the order of the command line. To boot from the first one without an initramfs, add `root=/dev/vda` (or a partition of it) to `--cmdline`.
  - `FILE` is a raw image or a block device. Other formats are not recognized: a qcow2 file would appear as a disk with the bytes of that file. Convert it first.
  - TiVisor always uses direct I/O (`O_DIRECT`), which asks the host not to cache the data a second time. The guest sees blocks of 512 bytes, which cannot be changed on the command line. **A file system or device that needs larger units for direct I/O, for example 4096 bytes, therefore cannot be used.** Disks with native 4K sectors are an example. The error message says which units the host needs. Some file systems accept direct I/O and use the cache of the host nevertheless. This was seen with btrfs, where disks work, but the data can be in memory twice.
  - The guest cannot give back space that it does not need any more: `fstrim` in the guest fails with `the discard operation is not supported`. So the file of a disk does not get smaller when the guest deletes files.
  - Data is safe after the guest has flushed it, as far as the storage of the host keeps its promises. This was tested by killing the process while a guest writes, and with a simulated disk that loses its cache. A real power failure of the host was not tested.
  - If the host cannot read, write or flush, the guest gets an I/O error (for writes, `--write-errors pause` changes that, see below), and a warning appears at most once a minute for each disk. After a failed flush, data can be lost that the guest wrote before it. The host reports that only once, so TiVisor lets every later flush of this disk fail too, also after a restart of the guest. If a guest does not use flushes, every write includes one, so its writes fail instead. Most guests then use the file system only for reading. Find out what is wrong with the storage, end the process, and check the file system before you use the disk again.
  - **`--write-errors pause` pauses the VM instead if a write fails because the host has no space (also because of a quota) or its storage has an I/O error.** The guest notices nothing, and nothing is lost. Some storage can accept a write, and only tell at the next flush that there is no space. Then the VM is not paused, and the guest gets the error of the flush. This needs `--api` or `--api-fd`, because the VM does not continue by itself. A warning on the standard error tells the disk and the error. `tivisor status` shows them too, and so does `tivisor events` if it ran before that. To continue:
    1. Correct the reason on the host, for example free some space.
    2. Run `tivisor resume --api PATH --retry-disks`. The disks try the writes again, and the VM continues at once. The exit code is 0 if the VM runs, and 3 if a write has failed again or the VM stays paused for another reason. The command waits up to a second for the results of these writes. If a write fails after the command has ended, the VM is paused again, and only the warning, `tivisor status` and a `tivisor events` that runs already tell it. This can also happen once after you have corrected the reason, because a write from before can fail late: then run the command again.
    - The clocks of the guest go on during the pause. After more than 10 minutes, Linux can return wrong times for a moment, as after `tivisor pause` (see the management API below).
    - It cannot be saved while a write waits. If you cannot correct the reason, `tivisor reset` or `tivisor terminate` is the only way: the writes are lost, and `tivisor run` ends with 5 after `terminate`. SIGINT and SIGTERM end the VM without asking the guest. Whenever the VM ends while a write waits, a warning says that data can be lost. The warning also comes if the guest has reset the disk before the write was repeated successfully. That alone does not change the exit code.
    - After a signal, a failed write does not pause the VM any more. If the guest needs that disk to turn its power off, it is only ended after the 30 seconds.
    - Errors of reads and flushes, and other errors of writes, still go to the guest.
  - The files are locked, so two VMs cannot write to the same disk. Several VMs can use the same image with `--read-only-disk`, but not the same block device: TiVisor opens block devices exclusively, because this is how it notices that the host has mounted one. Other programs do not notice this lock, and it may not work between hosts that share a file. Do not mount an image or change it while a VM uses it.
- **Identity:** programs in the guest can read who the VM is, for example cloud-init, `dmidecode` and `/sys/class/dmi/id` (SMBIOS). `--uuid UUID` sets the UUID of the system, and `--system-serial-number TEXT` its serial number, with up to 255 printable ASCII characters and no space at the beginning or the end. Without them, the guest is told that there is none.
  - **Give each VM its own UUID, and the same one at every start.** TiVisor does not store it. On its first start, systemd can take the UUID as its machine ID, so two VMs with the same UUID and the same image would have the same machine ID.
  - cloud-init can take a UUID that begins with `ec2` for a VM of Amazon EC2, so a warning appears. The same is true if the digits 7 and 8 are `ec` and the digit 5 is `2`, as in `45e12aec-…`, because some programs see the bytes in the other order.
  - Do not use secrets here. Programs in the guest can read the values, and so can users of the host, in the list of processes.
  - The VM also has a VM Generation ID. When it changes while the guest runs, Linux creates new random seeds, **but only if its kernel has the driver `vmgenid`**. The cloud image of Ubuntu 24.04 does not have it. Each start of `tivisor run` creates a new one, and a restart by the guest keeps it. `tivisor restore` creates a new one too, unless you choose `--generation-id keep`.
- **Network:** `--nic NAME,MAC` adds a virtio-net interface that is connected to the tap interface `NAME` of the host. This can be repeated. There can be 30 disks and network interfaces together, or 29 with `--firmware`.
  - The tap must exist and belong to the user. TiVisor does not create it and does not change the network of the host. As root, for example: `ip tuntap add tap0 mode tap user USER vnet_hdr`, and then `ip link set tap0 up`. Connect it to a bridge or give it an address, depending on what the guest should reach.
  - `MAC` is the address that the guest gets, for example `52:54:00:12:34:56`. Choose a different one for each interface in the same network. The MTU is the one that the tap has when TiVisor starts.
  - **TiVisor does not keep a guest from sending with the MAC or IP addresses of others.** Filter that on the host, for example with nftables, if you do not trust the guest.
- **Inherited descriptors:** at the start, `tivisor run` closes every file descriptor that it inherits, except for the standard streams. A file argument can still be exactly `/dev/fd/N` or `/proc/self/fd/N`, as in `--kernel <(command)`; that descriptor is closed after the file is opened, unless it is a standard stream (0 to 2). The socket of `--api-fd N` stays open too. Other paths to an inherited descriptor that is not a standard stream do not work, such as `/dev/fd/N/kernel`, `/proc/thread-self/fd/N`, or a symbolic link to `/dev/fd/N`. For a pipe that is a standard stream, use `/dev/stdin` or the number: with other paths to it, `tivisor` can wait forever. Symbolic links to normal files are fine. A lock that a script holds with an inherited descriptor, for example with `flock 9`, is not kept by `tivisor`, so let the script keep the descriptor open itself until `tivisor` has ended, and do not start `tivisor` with `exec` there.
- **Management API:** `--api PATH` creates a UNIX socket for programs that manage this VM. So far, it can tell what the VM is doing and what happens to it, pause it, restart it, save it, press its power button, connect to its serial port, and end it. `tivisor status --api PATH` prints the state, and `--json` prints the whole reply for other programs. `varlinkctl call PATH io.github.tjst-t.tivisor.vm0.GetStatus '{}'` does the same. The format is [Varlink](https://varlink.org), and the methods, including those that will follow, are in [the definition](docs/spec/02-management-api/io.github.tjst-t.tivisor.vm0.varlink).
  - `tivisor events --api PATH` prints a line for each event from now on, for example a restart or a disk error, until the VM has ended. Its exit code is then 0, whatever the reason was. It is 4 if the connection ends before that, for example because the process was killed. The VM never waits for whoever reads the events, so a slow reader can miss some, and a line says so. If the reader takes nothing for 60 seconds while events wait, the connection is closed, which also gives 4. In rare cases, the exit code of `tivisor run` is 3 although the last event has another result: `tivisor` has then panicked at its very end, and the exit code is right.
  - `varlinkctl call --more --timeout=infinity PATH io.github.tjst-t.tivisor.vm0.Subscribe '{}'` prints the same events as JSON. This needs systemd 257 or newer. Older versions of `varlinkctl` do not have `--timeout`, and give up when no event comes for 45 seconds, so they cannot follow a VM for long. **Without the event `ended`, the result of the VM is unknown, whatever the exit code of `varlinkctl` is.**
  - Up to 12 connections can follow the events of a VM or use its console at the same time. Another one gets the error `TooManyConnections`, and `tivisor events` then fails with 1. 4 of the 16 connections are always left for short requests, so `tivisor status` and `tivisor terminate` still work. A connection without a request is closed after 5 minutes. If other programs use up those 4 too, SIGINT and SIGTERM still end the VM.
  - `tivisor pause`, `resume`, `power-button` and `reset`, each with `--api PATH`, change the VM. While it is paused, the guest does nothing, but its clock goes on. `pause` returns when the guest has stopped, or gives up after 30 seconds, and the VM continues then. `power-button` only asks the guest to turn the power off, and does not wait; a paused guest sees it when it continues. `reset` restarts the VM at once, like the reset button of a computer, so everything is lost that the guest has not flushed to its disks. It prints the number of the next VM (`Boot:`) and does not wait for it: `tivisor events` shows its start. A paused VM is still paused after a reset. `resume` ends with 3 if a disk still keeps the VM paused (see **Disks** above).
  - **Do not pause a guest for more than 10 minutes if its programs depend on correct times.** When it continues after a long pause, Linux can return wrong times for a moment, even some that are smaller than before the pause. It then returns to the correct time. If you need a longer pause, [save](#saving-a-vm) the VM at once instead, and [restore](#restoring-a-saved-vm) it with the time of the save. A save at the end of a long pause does not help.
    - `tivisor resume` works after any pause. After more than 10 minutes, `tivisor run` prints a warning on standard error, and `tivisor events` shows it too (`long_stop`). A reset starts a new guest, which has missed nothing.
    - The 10 minutes have a margin, and the shortest pause that causes this is not known. In a test, it happened in 3 of 30 guests after a pause of 1300 seconds, with Linux 6.8.0-31 on 4 vCPUs (clock source `tsc`) and an Intel host with Linux 7.0. Other versions were not tested, and the reason is still being examined.
  - **If one of these commands fails with the exit code 4, nobody knows whether the VM has done it.** The message contains `--request-id` and `--instance`. Repeat the command with both, and the VM does it at most once. It remembers up to 56 commands for 10 minutes each, and refuses more until then, so try again some minutes later. `tivisor terminate` always works, and so does `tivisor resume` after a pause by `tivisor`. The message for any other exit code tells whether something has changed: only `the VM has begun with the request, but` means that. `tivisor resume` ends like this, for example, if the VM ends or fails just after it has begun to continue.
  - Only the same user and root can connect, and whoever can connect will be able to do everything with the VM. Put the socket into a directory that only this user can enter.
  - `--paused` prepares the VM and waits. The guest executes nothing before `tivisor resume --api PATH`, so there is time to pin the threads of the vCPUs to CPUs, for example. `tivisor status` shows the IDs of these threads. `tivisor restore --paused` waits before the restored guest continues, and leaves the saved data as they are until then. Its threads only exist after `tivisor resume`.
  - `--failure-timeout SECONDS` keeps a VM that has failed for this time, up to 604800 (7 days). `tivisor reset` starts it again, and `tivisor terminate` ends it. Without this argument, the process ends at once. While it waits, the disks stay locked. SIGINT and SIGTERM end the process at once, so a service manager does not have to wait longer. The exit code is 3 in all these cases. There is no wait if the VM fails before it has started.
  - `--api-fd N` is instead of `--api PATH`, for a program that starts `tivisor` and creates the socket itself. N is the number of an inherited descriptor, from 3 on, of a UNIX stream socket that listens already. TiVisor does not remove its file. If you use the same socket for the next process too, that can get requests that were meant for the last one. So most requests need the ID of the process then (`instance` in `tivisor status`), and the commands of `tivisor` always send it. The socket must not have the option `SO_PASSCRED`, `SO_PASSSEC` or `SO_PASSPIDFD`, and `SO_PASSRIGHTS` must not be off: with systemd, leave out `PassCredentials=` and similar settings, and `AcceptFileDescriptors=no`. `tivisor` also refuses `--api-fd` if it runs with the user ID 65534 (`nobody`), or the one in `/proc/sys/kernel/overflowuid`: in a user namespace, everybody whom the namespace does not know has this ID, and would be allowed. For the same reason, it refuses `--api-fd` if that file has the value 0, because they would all look like root, or if it cannot be read.
  - `--api-user UID` allows one more user, who can then do everything with the VM, also read the memory of the guest. It does not change the permissions of the file of `--api PATH`, so in practice it is for `--api-fd`. There, let only the users in question reach the socket, with the permissions of its file or directory: all others are refused, but can delay the requests.
  - There must be nothing at the path. The socket is removed when the process ends, but not if it is killed or aborts, or if the host does not support Landlock. Remove it then, after making sure that the process has ended.
  - Put the socket into a local file system, for example below `/run`. If a file system does not respond, for example that of a server in the network, the process can wait for it at its start, and at its end for the removal of the socket. No signal except for SIGKILL ends it then.
  - Use a directory that contains nothing else. If a guest takes over the process, it can remove the other files in this directory and below.
- **Restart:** when the guest restarts, the VM starts again in the same process.
- **RAM:** a VM is faster if the host backs its RAM with 2 MiB pages. By default (`--memory-allocation on-demand`), memory is allocated when the guest uses it, and it gets such pages only if the settings of the host in `/sys/kernel/mm/transparent_hugepage/` allow them. `advise` in `shmem_enabled` and `inherit` (the default) in `hugepages-2048kB/shmem_enabled` are recommended. Otherwise a warning appears once, and the VM runs anyway. Only the first 2 MiB are checked. If the state of the pages cannot be read, a different warning says so. With `--memory-allocation prepared`, TiVisor allocates all RAM first and then combines it to 2 MiB pages, which works with the default settings. It does not work with `deny` in `shmem_enabled`, and with some versions of Linux also not with `never` in `hugepages-2048kB/shmem_enabled`, or with `force` in `shmem_enabled` unless the other setting is `inherit`. In return, every start and restart takes longer, and the VM uses all of its RAM from the beginning. On a busy host, a restart typically took 2 seconds with 1 GiB of RAM and 7 seconds with 4 GiB, and at most 4.2 and 12 seconds. If the memory of the host is fragmented, only a part of the RAM gets such pages, and a warning tells how much. If less memory is available, the VM does not start, or ends with an error when it restarts. This check is only an estimate: if a cgroup has a lower limit, or other processes take the memory at the same time, the kernel can kill the process. If the available memory cannot be read, this is an error too; use `--memory-allocation on-demand` then. This argument can still change, like the others.
- **Console:** `tivisor console --api PATH` connects your terminal to the serial port of a running VM. It first shows up to 8 KiB of what the guest has printed before. The guest gets every key, also Ctrl+C, except for Ctrl+] and the key after it:
  - `Ctrl+]` and then `q` leaves the console. The VM continues. **A login in the guest stays open, and the next person at the console gets it, so log out before you leave.** `Ctrl+]` twice sends `Ctrl+]` to the guest, and `Ctrl+]` and then `?` shows a help. Many keyboards send the same with Ctrl+5.
  - Only one client can use the console. `--take-over` closes the connection of another one. With `--instance ID`, it only connects to the process that `tivisor status` has shown with this ID.
  - The connection stays while the VM is paused and when it restarts. When the VM ends, the command ends with 0. It ends with 1 if somebody else takes over the console, and with 4 if nobody can tell what has happened to the VM, for example because its process was killed. **If the host does not support Landlock, it mostly also ends with 4 when the VM has ended normally,** because the socket stays there. The exit code of `tivisor run` tells how the VM has ended.
  - The guest does not know the size of your terminal, and mostly assumes 80x24 characters. The help shows a command for the guest that sets it, such as `stty rows 50 cols 200`. **Run it after every login.** Without it, lines can appear over others in a larger terminal, for example after an editor. The guest mostly also assumes a simple terminal (`TERM=vt220`). `export TERM=xterm-256color` adds colors, and the keys Home and End.
  - To repair a guest that does not start or that you cannot log in to, see [below](#repairing-a-guest-at-the-serial-console).
  - The guest cannot send everything to your terminal: only what editors, menus and shells need for their display. The rest is dropped, for example access to the clipboard, titles, and questions to the terminal. The mouse does not work. **But the guest can print any text anywhere, also a message that looks like one of `tivisor`, or the prompt of your host.** You have only left the console if you have pressed the keys for it. So never type a password for something else because the guest seems to ask for it.
  - What you type mostly appears in the output of the guest, so it is also in the standard output of `tivisor run`, and in logs of it.
  - If the guest does not read, up to 1 MiB of input waits. What comes after that is dropped, and a warning says so. If the terminal is slow, old output of the guest is dropped, and a line says how much. The VM never waits.
  - If `tivisor console` is killed with SIGKILL, your terminal can stay in a state in which it does not show what you type. Then type `stty sane` and press Ctrl+J instead of Enter. If the text still looks wrong, run `reset`.
- **Output:** the serial port goes to the standard output, and messages of TiVisor go to the standard error. The VM never waits for whoever reads the output. If the reader is too slow, up to 256 KiB wait and the rest is lost. If the output is closed while the VM runs, or a write fails, for example because of a full disk or `ulimit -f`, the VM continues without it. A warning tells how much was lost, and the exit code stays the same. After the VM has ended, the process waits up to 10 seconds for the reader of the serial port. After a signal or `tivisor terminate`, this wait also ends when the reader has taken nothing for 1 second, which TiVisor sees in units of up to 4096 bytes. The process then waits up to 2 seconds for the reader of the messages. If the standard output is already closed when `tivisor` starts (`>&-`), the output disappears without a warning.
- **Terminals:** the output of a guest is untrusted. On a terminal, control characters and everything outside ASCII are shown like `cat -v` does, for example `^[` for ESC. Tabs and line ends stay, but a carriage return that does not end a line becomes `^M`, so the guest cannot write over a line. Every line of a message of TiVisor begins with `tivisor: `, also each part of a line that is too long and therefore divided, but a guest can print the same text. If both outputs go to the same place, as with `2>&1`, a message begins a new line even if the guest has not ended its own. TiVisor cannot see this if the same terminal was opened under two names, or if another program combines the outputs. If the memory or the stack of the process itself is exhausted, the last message comes from the runtime of the language and has no such prefix. To tell them apart for sure, send the standard error to a file, for example with `2>messages`. Files and pipes get the output unchanged. `| cat` therefore shows it unfiltered on a terminal, so use that only for guests that you trust.

## Saving a VM

`tivisor save` stores a running or paused VM in a directory. The VM needs `--api`.

```sh
target/release/tivisor save --api /run/vm1/api saved-vm --terminate
```

It creates the directory `saved-vm`, but not the ones above it, and writes the files `state` and `ram`. The file `ram` can be as large as the RAM of the VM; parts that the guest has never used need no space. When the command and `tivisor run` have ended, [restore](#restoring-a-saved-vm) the VM.

- **Without `--terminate`, the VM stays paused.** You can then copy its disks, because nothing writes to them any more. After that, use either `tivisor resume`, or the command that `tivisor save` has printed as its last line. It is `tivisor terminate` with `--instance` and `--unchanged-since`, and it only ends the VM if it has done nothing since the save. **If it refuses to do this because the VM has continued, was reset or has failed, do not use the copies:** they may not fit to the saved VM. The same is true if it does not know the job, which can happen if somebody else has saved the VM since then. It is also true if the process of the VM is gone or cannot be reached, if another process has its socket, and with exit code 4. Nobody can tell in these cases whether the VM has run after the save, so do not use its disks with the saved VM either. The only exception: if the same command succeeds when you repeat it, or has succeeded before and nothing has used the disks since then, the VM has not run. It can fail although the VM is still there, for example if the path for `--api` is wrong. **If the VM has ended and this command has never succeeded, do not use the saved VM: start it from its original disks with `tivisor run`.** This does not apply if `tivisor save` has said that the VM ends and has done nothing since the save: then the saved VM fits to its disks, and there is no command to run. If another process has the socket, first check that its VM does not use the same disks, for example because it continues the saved VM. If every start of this VM uses the same [ownership record](#preventing-that-a-vm-runs-twice), and nothing else has changed the disks, first try `tivisor restore` with `--ownership-claim continues`: it refuses if the saved VM may not have the last state, and tells how to go on. **Once the VM has run again, do not restore the saved one with the same disks,** but only with the copies from the pause. If somebody else has already continued or reset the VM when the command ends, a warning says so, and the exit code is still 0. The saved VM does not fit to its disks then, also if the VM is paused again. `tivisor terminate` without `--unchanged-since` ends the VM in any case, and then you do not learn whether somebody has continued it while you were copying.
- **With `--terminate`, the VM only ends if it has done nothing since the save, and if nobody is saving it again.** Otherwise it stays as it is, and the exit code is 3.
- **The files contain everything that the guest has in its memory, also its keys and passwords.** Only the user can read them. An existing directory keeps its permissions.
- While the files are written, their names are `state.partial` and `ram.partial`. They get the right names when both are complete and stored, so a directory with `state` and `ram` always has a complete VM, also after a power failure of the host. Files with these names are never overwritten: use a new directory for each save.
- If a save fails, for example because the disk is full, its files are deleted and the VM continues as before. If only the last step fails, which gives the files their names, they stay, and the exit code is 4: somebody could end the VM, and they would be the only copy of its memory. If `tivisor save` is killed, it cannot delete its files either. The next save into this directory then refuses to start and names the file. The save itself goes on in the process of the VM, so the VM can be paused then: `tivisor status` shows this, and `tivisor resume` continues it.
- **Delete files that end with `.partial` only when a later save of the same VM (the same instance in tivisor status), which began after the save of these files, has ended with exit code 0 or 3.** An earlier save is not enough: the files can have a newer state of the VM. A VM that you have started again, also from the same disks, is another instance, and its saves do not replace these files. If there is no such save, and the VM cannot be saved again or does not exist any more, delete them only when a restored VM has continued from them, or when you do not need the memory of the guest any more. There are two other exceptions: exit code 5, at the end of this point, and a VM that you have continued yourself, below. The files can contain secrets. If that VM has ended, they can be complete and the only copy of its memory. Compare the instance in `tivisor status` with the one in the message, because another VM can have the same socket later. While that VM exists, do not rename them, and do not end it: wait until no save uses them any more, save it again to a new directory, and delete them when the new save has ended with exit code 0 or 3. A VM that has failed cannot be saved again, so keep them then. If it has ended and you do not know whether it has run after the save, start it from its original disks instead. Only if you know that it has not run, give the files their names as described below, and use `tivisor restore`. **Nothing only checks the files:** `tivisor restore` refuses them if they are not complete, but otherwise it continues the VM at once. You can also delete them if `tivisor run` or `tivisor restore` has ended with exit code 5, and its warning says that the VM ended during a save: the files of that save are not usable then.
- **If the message says that at least one of the files was not found again,** another program has probably deleted, moved or replaced it. If `tivisor status` still shows the instance in the message, do not end that VM, because only it has the memory of the guest. Save it again to another directory, which no other program changes. If it does not, the VM can have ended: keep what is left, and look for the missing file, because the two can be the only data of the guest. A VM that has failed cannot be saved again, so do the same then. Delete the files that are left only when a later save of the same VM (the same instance in tivisor status), which began after the save of these files, has ended with exit code 0 or 3. If there is no such save, and the VM cannot be saved again or does not exist any more, delete them only when a restored VM has continued from them, or when you do not need the memory of the guest any more.
- **If the message says that the VM was saved, but that the last step has failed, the files are complete.** There are these ways to go on:
  - **If the VM ends,** it cannot be saved again. The message then says whether it has done nothing since the save. If it cannot tell this, run the command in the last line of the message at once, before you do anything with the files: if it succeeds, the VM has not run. Delete the files when a restored VM has continued from them, or when you do not need the memory of the guest any more.
  - **If the VM is still paused,** you can save it again to a new directory. Delete the files of the failed save only when the new one has ended with exit code 0 or 3: until then, they are the only saved data. You can also continue the VM with `tivisor resume`. The files do not fit to its disks any more after that, so delete them, unless you have copied the disks during the pause.
  - **To use the files,** move `ram.partial` to the name `ram`, and run `sync ram .` in that directory. Then move `state.partial` to the name `state`, and run `sync state .`. At the end, run `sync ..`, so that the directory itself is stored too. Do this in this order, so that `state` only exists together with its `ram`. `mv` overwrites files without asking: if another file has one of these names, move both files to a new directory on the same file system instead, and do all of this there. If one of the two `.partial` files is missing, it already has its name and only needs the `sync`. If `sync` reports an error, the file is not stored safely, so do not end the VM. **Before you restore the VM, make sure that its disks, or the copies that you use, are as they were at the save:** the VM must not have run between the save and the copy, and nothing else may have written to them. `tivisor restore` checks that `state` and `ram` belong together, but it does not find every change of the disks. If the VM has ended and you do not know whether it ran after the save, nothing can tell you later whether the files still fit. If the VM is still paused, end it only after the files have their names, with the command in the last line of the message.
- The guest stands still for the whole time. That is mostly the time to write its RAM. `--timeout-seconds N` (60 by default) only limits how long it takes to stop the VM, to flush its disks and to record a few hundred blocks of each, which `tivisor restore` compares.
- Ctrl-C, SIGTERM or SIGHUP cancels the save. If it is too late for that, the files stay, and the VM is not ended even with `--terminate`. A second signal ends the command at once, but the save can go on in the process of the VM.
- **A warning about disks that could not be flushed** means that data can be missing there that the guest believes to be written, in this VM and in the saved one. The VM is then not ended, so that you can decide what to do.
- **A warning that only some blocks of a disk were recorded** means that the disk was too slow or could not be read. The saved VM is complete, but `tivisor restore` finds a wrong or changed disk less often. If it says that no block was recorded, `tivisor restore` does not compare that disk at all, so make sure yourself that it is the right one and has not changed.

| Exit code | Meaning |
|---|---|
| 0 | The files are complete. The VM is paused, or ends with `--terminate` |
| 1 | There is no saved VM. The message tells the reason and what the VM does |
| 2 | The command line is wrong |
| 3 | **The files are complete,** but this command has not ended the VM although you gave `--terminate`. The message tells the reason. The VM can also be gone already. Then the message says that it has done nothing since the save, or that nobody knows this, and what to do. If the VM has continued since the save, do not restore the saved one with its disks as they are now |
| 4 | Nobody knows whether the VM was saved, for example because its process was killed, or whether it has ended. Also if the files could not get their names, for example because another program has changed them. The message tells which. Files that could still be needed are not deleted. Also if there is no saved VM, but `state` or `ram` could not be deleted |
| 129, 130, 143 | SIGHUP, SIGINT or SIGTERM canceled the save. There is no saved VM |

## Restoring a saved VM

`tivisor restore` continues a VM where it was saved: its guest does not start again, and its programs and open files are still there. **A guest without the driver `vmgenid`, for example the cloud image of Ubuntu 24.04, does not create new random seeds after this;** see the VM Generation ID below. This continues the VM that `tivisor save` has stored in `saved-vm`:

```sh
target/release/tivisor restore saved-vm \
    --kernel .tmp/test-kernel/vmlinuz \
    --initramfs .tmp/example.cpio.gz \
    --cmdline "console=ttyS0 panic=-1" \
    --disk disk.raw
```

The number of vCPUs, the size of the RAM, the UUID and the serial number come from the saved VM. Everything that is outside the VM has to be given again:

- **Disks and network interfaces:** the same `--disk`, `--read-only-disk` and `--nic`, in the same order. `tivisor restore` refuses another number, size, MAC address or MTU. If the MTU differs, first check that it is the right tap. The MTU is the one of the tap, so set it there. **Each disk must have exactly the content of the moment of the save.** With any other content, the guest destroys its file system, because it still knows the old one. `tivisor restore` compares a few hundred blocks of each disk with checksums from the save, and refuses the disk if one is different. This finds most mistakes, for example two disks of the same size in the wrong order, or a disk that a VM has used after the save. **It cannot find all of them,** for example a few seconds of use after the save. So it also prints which file each disk of the guest gets, for example `PCI slot 2 of the guest has --disk "disk.raw"`, before the guest runs. It does not wait for an answer, so check the order before you start it. The first disk is in slot 2, and the order has to be the one of the saved VM.
- **Kernel, initramfs and command line:** the same as for the saved VM. The guest does not need them until its next restart, and `tivisor restore` does not compare them.
- **A VM that was started with `--firmware`** needs none of these three, and no `--firmware` either. The saved VM contains its firmware and its UEFI variables. It keeps this firmware, also when it restarts. To use a new image, turn the VM off and start it with `tivisor run`. As always, a restart removes the variables.
- `--memory-allocation`, `--isolation` and all arguments for the management API work as for `tivisor run`. So do signals, the console and everything else above.

**Before you use this, you have to know:**

- **Only one VM may continue from the same saved data.** An [ownership record](#preventing-that-a-vm-runs-twice) prevents most mistakes. Two of them would write to the same disks, and use the same address in the network and the same keys. If you want copies, each needs its own copy of the disks and another place in the network, and programs in the guest still have the same secrets. Without the driver `vmgenid` (see below), the kernels of the copies can even produce the same random numbers, for example for new keys.
- **The saved data contain everything that the guest had in its memory, also its keys and passwords.** Keep the directory so that no other user can read it, and delete it when you do not need it any more.
- **So far, only a version of TiVisor that uses the same format can restore the saved data.** So before you update TiVisor, restore each saved VM that has not continued yet. A VM that was started or restored before the update keeps running with the old version, and is saved in its format, even if the command `tivisor save` is new. To move it to the new version, turn the guest off, and start it again with `tivisor run`. Keep the old version until no saved VM needs it. Never use the data again from which a VM has already continued.
- **Do not change the files before the VM runs.** `tivisor` finds many kinds of damage, but not all, because the content of the RAM has no checksum. When the message `restored the saved VM` has appeared, the files are not used any more.
- The RAM has a limit, so that damaged files or a mistake do not fill the memory of the host: what the host has available, or `--max-memory-mib`. This does not promise that the memory is enough. For example, the limit of a container is not seen.
- By default, the VM gets a new VM Generation ID, which tells the guest that it may be a copy. Linux then creates new random seeds, but only with the driver `vmgenid`. In Ubuntu it is in the package `linux-modules-extra`, which the cloud image does not contain. `modinfo vmgenid` in the guest shows whether it is there. Even with it, a copy is not safe by itself: programs keep what they already had in memory. `--generation-id keep` keeps the old one. This is only right if nothing else ever continues from the same data.

**Time:** by default (`--time saved`), the clock of the guest continues with the time of the save, so it is late until something corrects it, for example NTP. With `--time real`, all clocks advance by the time since the save.

- `--time real` needs the right time on both hosts. If the clock of this host is before the time of the save, a warning appears and the VM continues with the time of the save.
- With `--time real`, the guest may miss 10 minutes, including the time that it was already stopped before the save. `--max-stopped-seconds N` allows another limit. **With more than 10 minutes, Linux can return wrong times for a moment, even some that are smaller than before the save.** Programs that measure time can fail then. A warning (`the guest was stopped for`) says so, also if the guest had been stopped for that long before the save.
- Linux can print a warning about `rcu_tasks` once after a large advance. This was seen when a guest was saved just after its start and then advanced by an hour. It continued to work.

**If it fails,** the exit code tells whether this attempt has left the saved data as useful as before:

| Exit code | Meaning |
|---|---|
| 1 | The VM was not restored. This attempt has not run the guest, and has changed nothing in the saved data and on the disks. Correct what the message says. If the files are damaged, another attempt fails in the same way |
| 3 | The VM may have run, and could not continue. **Do not restore the same data again:** the disks may have changed since then |

All others are the same as for `tivisor run`. **If it ends with anything but 1 or 2, do not use the data again.** This includes an end without a message, for example when the host has too little memory and kills the process (a shell shows 137). It stays so if a later attempt with the same data ends with 1, because that is only about the later attempt.

**Do not let anything start `tivisor restore` again automatically,** for example `Restart=on-failure` or `Restart=always` of systemd, or the restart policy of a container. The second start would continue from the same data with disks that the first one has changed, and destroy the file systems of the guest. The same happens if a service for `tivisor restore` starts with the host, for example after `systemctl enable`: even with `Restart=no`, every start of the host would restore the same data again.

## Preventing that a VM runs twice

Two processes with the same VM, or two restores of the same saved data, destroy the file systems of the guest. An **ownership record** prevents this for the commands that use it. It is optional. Create one for each VM, and use it for every start of this VM:

```sh
target/release/tivisor ownership create vm1.ownership
target/release/tivisor run --ownership vm1.ownership --ownership-claim continues \
    --firmware .tmp/firmware/OVMF.fd --cpus 1 --memory-mib 1024 --disk disk.raw
```

`tivisor` then refuses to start a VM that already runs on this host, and [saved data](#saving-a-vm) that do not have the last state of the VM. When the VM ends, the record tells whether it was stopped properly, and which saved data continue it.

`--ownership-claim` is what you know about the disks. `tivisor` cannot find this out, and there is no default:

| Value | Meaning | VM Generation ID |
|---|---|---|
| `continues` | The disks are as they were at the last end of the VM | The one of the record. `tivisor restore` creates a new one, except with `--generation-id keep` |
| `rolled-back` | You have set the disks back to an earlier moment, for example with a snapshot | A new one, so that the guest can learn it |
| `unknown` | You do not know it. Only for `tivisor run` | A new one |

**If `tivisor run` refuses because the last state is in saved data,** you have two possibilities:

1. Continue the VM: `tivisor restore` with the directory of the saved data and `--ownership-claim continues`, if nobody has changed the disks since then.
2. Give the saved data up, and start the VM without them: `tivisor run` with `--ownership-claim rolled-back`. **What the guest had in its memory is then lost, as after a power cut, and these saved data cannot be used with these disks any more.** Delete them.

**If `tivisor restore` refuses because the data do not have the last state,** the VM has run after the save, or may have done so. The message tells which. Its disks have changed since then, and the memory in the saved data does not fit to them. **First set the disks back to the moment of the save. Only then use `--ownership-claim rolled-back`.** `tivisor` believes this and cannot check it. If it is not true, the guest destroys its file systems. If you have no disks from that moment, delete the saved data and use `tivisor run`.

**If the message says that the last state is in other saved data,** first look for those: `tivisor restore` with their directory and `--ownership-claim continues` continues the VM. With the wrong directory, it refuses again and changes nothing. To set the disks back for older data gives the newer state up.

**After `SIGKILL` or a power cut,** the record does not say whether the VM was saved at its end, also if `tivisor save` has succeeded before. Nobody knows then whether the VM has run after the save, so `tivisor restore` refuses. Copies of the disks from after the save are only right if they were made while the VM was still paused by the save, or had ended because of it. A copy from later does not fit if the VM has continued in between. `tivisor run --ownership-claim continues` still works: it warns, and the guest starts as after a power cut. **Saved data from after the last start of the VM are then lost,** because they do not fit to the disks any more. If you need them, copy the disks before you start the VM again, also if a service manager would do that by itself.

**You also have to know:**

- **This only protects against commands that use the record.** `tivisor run` without `--ownership`, other programs that use the disks, and other hosts do not see it. Each disk is also locked while a VM can write to it, with or without a record.
- The record belongs to this host, which it knows by its `/etc/machine-id`. The record only contains a hash of it. If the machine ID changes, `tivisor` refuses the VM. Create a new record in another directory then, but only if the VM cannot run anywhere else. The new record knows nothing about saved data. If the VM was saved when it ended last, restore it before any `tivisor run`, or what the guest had in its memory is lost. That needs `--ownership-claim rolled-back`, which is only right if the disks are still as they were at the save, or were set back to it.
- Put no other files into the directory, and no directories either. The process may change and delete everything in it while the guest runs, so a guest that takes the process over can do that too.
- Never copy, move or replace the directory while the VM runs, and never use it for two VMs. Do not create a new record because `tivisor` refuses a start: the new one knows nothing about the VM. If you set the whole host back to an earlier moment, the record goes back too, and cannot notice it.
- The host has to support Landlock, because the process writes the record while the guest exists. Without it, `tivisor` refuses to start. With `--isolation off` it starts, but then nothing protects the files of the host from a guest that takes over the process.
- At its end, the process waits up to 5 seconds for I/O of the VM that is not finished, and for others that change the record. If it cannot write that the VM was stopped, a warning says so, and the next `tivisor run` treats the VM as after a power cut. `tivisor restore` then refuses saved data of the VM, **also after a `tivisor save --terminate` that has succeeded.** **Only if a message also says `The disks still fit to`,** and nothing else has used the disks since: copy the disks before anything changes them. The message names the saved data: those that this `tivisor restore` was given, or those of the last save from this process, with their ID. **If it names those that this `tivisor restore` was given, use no others with these disks,** even if `--ownership-claim continues` accepts them: if you have set the disks back, the record can still have newer data as the last ones. If it names an ID, `tivisor restore` helps you to find these data: it prints the ID of the saved data in its directory before it uses them, and with `--ownership-claim continues`, it does not use the wrong ones. Look also at the files of a `tivisor save` that has ended with exit code 4 or was stopped: the VM can have finished that save nevertheless. If their names end with `.partial`, first [give them their right names](#saving-a-vm). To restore exactly these data with the copies, `--ownership-claim rolled-back` is right. **With saved data of another moment, also newer ones, it would destroy the file systems of the guest.** **Without this sentence, do not restore the saved data with these disks, and not with copies that you make now either.** Somebody else may have run the VM with the disks, for example if the warning says that the record has changed. Only disks from the moment of the save fit then, such as a snapshot from that moment. Before you start the VM again, make sure that it does not run anywhere else.
- If a VM could not start, or could not be restored and has changed nothing (exit code 1), the record is as before, so you can correct the mistake and use the same command again. If the record could not be set back, a message says that the VM counts as not stopped properly.
- If you end `tivisor run` with a signal before its guest runs, or `tivisor restore` before the first device of the VM continues, the record is as before too. After that, the restored data count as used, even if the guest has not run yet, because a device may have changed a disk. The exit code does not tell which one it was. With `--ownership-claim continues`, you can simply use the same command again, although [these exit codes](#restoring-a-saved-vm) usually forbid it: it refuses if the saved data were used. **Not so with `rolled-back`:** set the disks back again first, because the guest may have changed them. **Once you have set the disks back, only use the saved data from that moment with them,** whatever messages appear. If the guest has not run yet, the record can still have newer saved data as the last ones, and accepts them with `--ownership-claim continues`, although they would destroy the file systems of the guest. Mostly, a message warns about this, but not if the attempt fails before it reads the record, for example because of a wrong path.

## Running VMs as services of systemd

`examples/systemd/` has units that run each VM as a service, with its own user, a private directory for its socket, write access to its own disks and devices only, and limits for memory and CPU time. **[docs/systemd.md](docs/systemd.md) shows how to set up a VM with them,** and how to stop, save and restore it.

- **This protects** the host, the other VMs and their data from a guest that has taken over the process of its VM. That guest can still do everything with its own VM and its disks.
- **This does not protect** a VM from the administrator of the host, against guests that learn secrets of others through a shared CPU, or against bugs of the kernel of the host.
- **A saved VM does not start by accident:** the normal service refuses to start while a saved VM is there, also with the host. Another service restores it, only once and only when you start it.

## Starting from a disk with UEFI

With `--firmware` instead of `--kernel`, the VM starts UEFI firmware, which starts the boot loader of a disk. The boot loader chooses the kernel, so it can be one that the guest has installed. The firmware is OVMF, a part of [EDK II](https://github.com/tianocore/edk2). This builds it from the official source, in a fixed version and with fixed options, and stores it as `.tmp/firmware/OVMF.fd`:

```sh
scripts/build-firmware.sh      # downloads about 120 MB, builds for some minutes in /var/tmp
```

The script lists missing tools, and warns if the result is not the image that was tested. Its comments explain the options. The image has `SECURE_BOOT_ENABLE`, but **this does not protect a VM with Secure Boot**: the image contains no keys, so it also starts programs without a signature. This project does not distribute the image or the source. EDK II has the license BSD-2-Clause-Patent, and the image also contains software with other licenses, such as OpenSSL (Apache-2.0). If you give the image to others, you must include the licenses of all these parts. They are in the source of EDK II and of its submodules.

This example starts a cloud image that was converted to a raw disk (`qemu-img convert -O raw`):

```sh
target/release/tivisor run \
    --firmware .tmp/firmware/OVMF.fd \
    --disk disk.raw --read-only-disk seed.iso \
    --cpus 2 --memory-mib 2048
```

With a network interface (`--nic`), this was tested with the cloud images of Ubuntu 24.04, Debian 13 and Rocky Linux 10, whose settings came from a NoCloud ISO (`seed.iso`): login with SSH, repeated restarts, and a restart with a new kernel that was installed in the guest.

- **UEFI variables are lost at every restart.** The guest can write them, and that seems to succeed: it can also read them again. But they are only in its RAM. This affects a boot order or a next boot that `efibootmgr` sets, and keys that are enrolled with `mokutil`. TiVisor cannot see that the guest writes them, so there is no warning.
- **Secure Boot does not protect the VM.** The guest sees it as disabled and in the setup mode. Keys that the guest enrolls are lost at the next restart too.
- **Boot order:** the firmware tries the disks in the order of the command line. On each one, it looks only for `\EFI\BOOT\BOOTX64.EFI`, as on removable media, because there are no variables that name another file. Cloud images usually have this file. The firmware does not boot from the network.
- **If no disk has a boot loader,** the firmware prints `No bootable option or device was found` and waits for a key. With `tivisor console`, you can press one, and use the menus of the firmware with the arrow keys, Enter and Esc. The VM does not end by itself. The firmware does not react to the power button either, so after SIGINT or SIGTERM the VM ends after 30 seconds if there is a disk that the guest can write to, and at once otherwise.
- `--initramfs` and `--cmdline` cannot be used, because the boot loader decides about both. The guest shows messages on the serial port only if its own settings say so, as in cloud images.
- The VM needs at least 256 MiB of RAM and one disk, and can have 29 disks and network interfaces together.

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

## Tests

The tests need a host that passes `cargo run -- check`, a Linux kernel from an official Ubuntu package, and the UEFI firmware:

```sh
scripts/fetch-test-kernel.sh   # needs curl and dpkg-deb, stores the kernel and two drivers in .tmp/
scripts/build-firmware.sh      # see above
cargo test
```

The tests of the disks also need `mke2fs` (package `e2fsprogs`), and a `target` directory on a file system with direct I/O in units of 512 bytes, such as ext4 on most disks.

Without KVM, the kernel, the firmware or one of these, the affected tests fail; they are never skipped.

Some tests take minutes, so `cargo test` shows them as ignored. This runs all of them, which takes about an hour (hours on a very busy host), and shows the exit code and the time of each part at the end:

```sh
scripts/long-tests.sh          # needs 16 GiB of available memory, and 4 GiB in /tmp
scripts/long-tests.sh clock    # only one part, here the long tests in tests/clock.rs
```

The tests with a real tap interface are separate, because they need the permission to create one:

```sh
scripts/tap-tests.sh           # needs ip, tc, unshare and setpriv
```

The script creates the interfaces in a new network namespace, which ends with it, so the network of the host does not change. If the host does not allow user namespaces, the script says so and uses `sudo` for that step. The tests themselves run without privileges. `cargo test` never uses `sudo`. It covers most of the same code with sockets instead of a tap.

One test uses the management API with `varlinkctl` (systemd 255 or newer), which not every host has:

```sh
scripts/varlink-tests.sh
```

Another script uses Ubuntu only through the serial console: the boot menu, the login, editors, and the repairs [above](#repairing-a-guest-at-the-serial-console). It uses tmux to see the screen, takes about 7 minutes, and downloads 600 MB the first time:

```sh
scripts/console-tests.py       # needs tmux, python3, and what scripts/try-ubuntu.sh needs, but no sudo
```

The [units for systemd](#running-vms-as-services-of-systemd) are tested in a VM with Debian 13, so the host does not change. This takes about 20 minutes, and downloads 420 MB the first time:

```sh
scripts/systemd-tests.sh       # needs nested virtualization, QEMU, 8 GiB of memory, and 5 GiB in .tmp/
```

To run the tests with the KVM of another version of Linux, in a VM on this host:

```sh
scripts/test-on-kernel.sh 6.12         # what `cargo test` runs, without the documentation tests
scripts/test-on-kernel.sh 6.18 clock   # long tests, named as for long-tests.sh
```

One test needs root to become other users. Elsewhere, it succeeds without testing anything, and only says `NOT TESTED`, which `cargo test` hides without `-- --nocapture`. So run it in that VM after changes to `--api-user` or `--api-fd`:

```sh
TEST_AS_ROOT=1 TEST_NAME=start::one_more_user_can_connect scripts/test-on-kernel.sh 6.12
```

This needs nested virtualization, QEMU, and 32 GiB of memory by default. The script lists what else it needs, and does not change the host. The KVM of the host is still involved, so this does not replace a test on a physical host.

Tests that only measure run if `TIVISOR_MEASURE` is set. See [`measure.rs`](crates/tivisor/tests/common/measure.rs).

## License

Apache-2.0. See [`LICENSE`](LICENSE).
