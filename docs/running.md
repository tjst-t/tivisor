# Running a VM

The commands on this page need `tivisor` in the `PATH`, see [the README](../README.md#get-tivisor).

`tivisor run` runs one VM, and ends when the VM ends. This page describes its arguments. To run Ubuntu without knowing them, [use the script](try-ubuntu.md). `tivisor run --help` lists all arguments, and `tivisor help` all commands. They can still change.

In short:

- `--firmware FILE --disk FILE` starts a system from its disk [with UEFI](uefi.md). `--kernel FILE` starts a Linux kernel directly, as in the example below.
- `--api PATH` creates a socket. You need it to [control](management-api.md) and [save](save-restore.md#saving-a-vm) the VM, and for its [console](serial-console.md).
- **Ctrl-C asks a guest with a writable disk to turn its power off,** and ends the VM after 30 seconds, or with the second Ctrl-C.
- Disks are raw images. Convert others first, for example with `qemu-img convert -O raw`.

## Example

This example needs [the source of TiVisor](../README.md#get-tivisor), not only the archive of a release. It uses the kernel of the tests and a small initramfs with a static [BusyBox](https://busybox.net/) (`busybox-static` on Debian and Ubuntu):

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

tivisor run \
    --kernel .tmp/test-kernel/vmlinuz \
    --initramfs .tmp/example.cpio.gz \
    --cmdline "console=ttyS0 panic=-1" \
    --cpus 2 --memory-mib 256
```

The guest only shows messages if the command line of the kernel contains `console=ttyS0`. With `panic=-1`, the kernel restarts the VM after a panic instead of waiting forever. The arguments can still change; `tivisor run --help` lists them.

## Exit codes

| Exit code | Meaning |
|---|---|
| 0 | The guest turned the power off, also after a signal has asked it to do that (see below), or `tivisor terminate` ended the VM |
| 1 | The VM could not start, for example because a file is not a kernel. For `tivisor restore`, see [its page](save-restore.md#restoring-a-saved-vm) |
| 2 | The command line of `tivisor` is wrong |
| 3 | The VM started, but could not continue. Also if a thread of a vCPU or the main thread panicked, which is a defect of `tivisor` itself |
| 5 | `tivisor terminate` ended the VM during a save, after a save that has failed, or while a write to a disk still waited (`--write-errors pause`). The newest state of the guest can then be lost. After a failed save, this only counts until a save has succeeded, `tivisor resume` has succeeded or the VM was reset |
| 134 | `tivisor` ended itself with the signal SIGABRT, because it could not continue after a panic |
| 130, 143 | SIGINT or SIGTERM ended the VM |
| 159 | The host ended `tivisor` with the signal SIGSYS, because it made a forbidden system call (see below) |

## Isolation

Before the VM starts, `tivisor run` gives up everything that it does not need any more. From then on, it cannot open or create files, start programs, or create sockets, not even if a guest finds a bug and takes over the process. This needs no root and no configuration. The memory of the process is also hidden from other programs of the same user, so a debugger cannot attach to it, and it leaves no core dump.

- **Exit code 159:** the process may only make the system calls that TiVisor needs (seccomp), and each thread only some of them. A forbidden one is a bug of TiVisor, or an attack. The host then ends the process with the signal SIGSYS, without a message of TiVisor. A shell shows the exit code 159. If the host has an audit log, it contains the name of the thread (for example `vcpu-0`, `virtio` or `disk`) and the number of the system call. Please report such an end. Until there is a new version, `--isolation off` can help.
- `--isolation off` turns most of this off, to find the reason of a problem. A warning appears each time. The threads that handle the data of devices and of the management API still have their lists of system calls. Do not use it with guests that you do not trust.
- `tivisor check` shows whether the host supports this. Without seccomp, the VM does not start. Without Landlock, a warning appears and the VM starts. The list of system calls still keeps it from opening files, but the socket of `--api` stays there at the end.
- Do not run `tivisor` as root. It is not necessary. If it runs as root anyway, for example in a container, a warning appears, and it gives up the privileges of root after it has opened its files (this was tested in containers, and as the real root of a virtual machine with Linux 6.12). But the files of root stay its own.
- All VMs of one user can reach the same files until they have started. For guests that do not trust each other, use a different user for each VM, and limit their CPU time and memory, for example [with systemd](systemd.md).
- **Containers:** `tivisor run` works in a container with all of this, if the container gets `/dev/kvm`. As a normal user with Docker, for example: `--device /dev/kvm --user 1000:1000 --group-add "$(stat -c %g /dev/kvm)"`. With Docker, the options `--cap-drop ALL`, `--security-opt no-new-privileges` and `--read-only` are possible too. **Do not use `no-new-privileges` with Podman.** This is not supported yet: `tivisor` can then refuse to start, because it could not pause the VM or end it correctly. `tivisor` sets `no_new_privs` for itself anyway, unless you use `--isolation off`. **Give the container more time to stop,** for example `--stop-timeout 90`: `docker stop` kills it after 10 seconds by default, but a guest that can write to a disk has 30 seconds to turn its power off. With [`--shutdown-timeout`](#signals), use at least 60 seconds more than that. With an [ownership record](save-restore.md#preventing-that-a-vm-runs-twice), also give it the machine ID of the host with `--volume /etc/machine-id:/etc/machine-id:ro`, and keep the record in a directory of the host. Without this file or with an empty one, `tivisor` refuses the record. **With a machine ID from the image, containers on different hosts look like the same host, so the record does not notice that the VM may run on the other one.** This was tested with Docker 26 and Podman 5 on Debian 13, but not with network interfaces.

## End a VM

### Signals

SIGINT (Ctrl-C) and SIGTERM end the VM. If the guest can write to a disk, the first signal presses its power button and waits up to 30 seconds, or the time of `--shutdown-timeout`, and the exit code is 0 if the guest turns its power off. If the guest has not enabled the button yet or restarts, the button is pressed as soon as that is possible. A guest that enables it but does not react, for example because no program waits for it yet, is not asked again. After this time, or with the next signal, the VM ends without the guest. The same signal within a second after the first one is ignored, because some programs send it twice, for example `timeout`. This does not apply to a VM that ends at once anyway. Everything is then lost that the guest has not flushed to its disks, as with a power failure. A guest without a writable disk is not asked, and ends at once. So does a paused VM, because its guest cannot react: use `tivisor resume` first if the guest shall save its data. A signal while the process already ends makes it exit without waiting any longer for the VM or for the reader of the output. Only with [`--ownership`](save-restore.md#preventing-that-a-vm-runs-twice), it still waits up to 5 seconds, so that the record can say how the VM has ended. The exit code is then still the result of the VM, if there is one, and the reason of a failure still appears if somebody reads it within a second. If a part of the VM fails only after the guest has turned the power off, the exit code is 3, or 0 if a signal ended the process before.

**`--shutdown-timeout SECONDS` gives the guest more or less time than the 30 seconds,** from 1 to 86400 (1 day). `tivisor run` and `tivisor restore` have it. It is not saved with a VM, so give it to `tivisor restore` again. The time begins with the first signal, and a restart of the guest does not extend it. It changes nothing where the guest is not asked, and no other limit. Too little time is as bad as a power failure for the guest. To end a VM without asking the guest at all, use `tivisor terminate`. **If something else ends the process, such as a service manager, also give that more time,** see [Time until the end](#time-until-the-end).

### Through the management API

`tivisor terminate --api PATH` ends the VM at once, like a power failure, and does not ask the guest. The exit code of `tivisor run` is then 0, or 5 as in the table above, and the message `the VM was ended through the API` appears. If the VM ends already for another reason, for example after a signal, the exit code belongs to that reason. The command does not wait for the end of the process. With `--instance ID`, it only ends the process that `tivisor status` has shown with this ID, and not another one that uses the same path by now.

### Time until the end

**Before you start another VM with the same disks or the same ownership record, wait for the end of this process.** If a second signal has ended the VM, they can stay locked until then, even if [`tivisor events`](management-api.md) has already shown the end.

After the first signal, the process ends within about 74 seconds, or 44 seconds if the guest cannot write to a disk. With `--shutdown-timeout`, the 74 seconds become this time and 44 seconds more. After `tivisor terminate`, it ends within about 44 seconds, also if the guest can write to a disk. The limit consists of the time for the guest, 32 seconds for the threads of the VM, up to 10 seconds for the reader of the serial port, and 2 seconds for the reader of the messages. With [`--ownership`](save-restore.md#preventing-that-a-vm-runs-twice), add 5 seconds. **Give a service manager at least 60 seconds more than the guest has** before it kills the process, for example `TimeoutStopSec=90` for systemd with the default of 30 seconds. This does not include the time that the host needs to free the RAM and to end the system calls for the disks that it has begun. These transfer at most 4 MiB each, but storage that does not answer can delay the end without a limit. With `RUST_BACKTRACE`, a panic can take 10 seconds more.

## Restart

When the guest restarts, the VM starts again in the same process.

## Devices

The VM has a serial port, a virtio-rng for random numbers, and the disks and network interfaces of the command line.

## Disks

`--disk FILE`, `--read-only-disk FILE` and `--disk-with OPTIONS,file=FILE` add a virtio-blk disk each, in the order of the command line. To boot from the first one without an initramfs, add `root=/dev/vda` (or a partition of it) to `--cmdline`.

- `--disk-with` is for options, which are separated by commas: `read-only`, `discard` and `io-threads=N`. An example is `--disk-with discard,io-threads=32,file=disk.raw`. `file=` has to be the last one, because everything after it is the name of the file, also commas. `fd=N` can be there instead, for [a disk that is already open](#files-that-are-already-open). Without options, `--disk-with file=FILE` is the same as `--disk FILE`, and with `read-only`, it is the same as `--read-only-disk FILE`.
- **`io-threads=N` sets how many reads and writes of a disk the host does at the same time,** from 8, the default, to 64. All disks of a VM can have 256 together. The guest does not see the number, and it can be another one when a saved VM is restored.
  - **More helps if the guest has many requests at once and the storage can do them in parallel.** In [a measurement](spec/04-devices/06-queues.md#33-io-用のスレッドの数) with 128 small random requests at once, 64 threads read about 4 times as much as 8. It does not help if the guest only waits for one request at a time, and it did not make large sequential requests clearly faster.
  - **Do not increase it for slow storage.** A save and a restart of the guest wait until the host has finished what it has begun, and fail after 30 seconds. For reads and writes alone, each disk can need about 2 MB/s for that with 8 threads, but about 18 MB/s with 64.
  - Each thread above 8 can need 1.25 MiB more memory, which matters for a limit such as [`MemoryMax=`](systemd.md#limits).
- **TiVisor does not limit the speed of a disk.** The host can do that, [for example with systemd](systemd.md#limits).
- `FILE` is a raw image or a block device. Other formats are not recognized: a qcow2 file would appear as a disk with the bytes of that file. Convert it first.
- TiVisor always uses direct I/O (`O_DIRECT`), which asks the host not to cache the data a second time. The guest sees blocks of 512 bytes, which cannot be changed on the command line. **A file system or device that needs larger units for direct I/O, for example 4096 bytes, therefore cannot be used.** Disks with native 4K sectors are an example. The error message says which units the host needs. Some file systems accept direct I/O and use the cache of the host nevertheless. This was seen with btrfs, where disks work, but the data can be in memory twice.
- Data is safe after the guest has flushed it, as far as the storage of the host keeps its promises. This was tested by killing the process while a guest writes, and with a simulated disk that loses its cache. A real power failure of the host was not tested.
- If the host cannot read, write or flush, the guest gets an I/O error (for writes, `--write-errors pause` changes that, see below), and a warning appears at most once a minute for each disk. After a failed flush, data can be lost that the guest wrote before it. The host reports that only once, so TiVisor lets every later flush of this disk fail too, also after a restart of the guest. If a guest does not use flushes, every write includes one, so its writes fail instead. Most guests then use the file system only for reading. Find out what is wrong with the storage, end the process, and check the file system before you use the disk again.
- **`--write-errors pause` pauses the VM instead if a write fails because the host has no space (also because of a quota) or its storage has an I/O error.** The guest notices nothing, and nothing is lost. Some storage can accept a write, and only tell at the next flush that there is no space. Then the VM is not paused, and the guest gets the error of the flush. This needs `--api` or `--api-fd`, because the VM does not continue by itself. A warning on the standard error tells the disk and the error. `tivisor status` shows them too, and so does `tivisor events` if it ran before that. To continue:
  1. Correct the reason on the host, for example free some space.
  2. Run `tivisor resume --api PATH --retry-disks`. The disks try the writes again, and the VM continues at once. The exit code is 0 if the VM runs, and 3 if a write has failed again or the VM stays paused for another reason. The command waits up to a second for the results of these writes, or longer if it knows that one has failed and the VM is not paused yet. If a write fails after the command has ended, the VM is paused again, and only the warning, `tivisor status` and a `tivisor events` that runs already tell it. This can also happen once after you have corrected the reason, because a write from before can fail late: then run the command again.
  - The clocks of the guest go on during the pause. After more than 10 minutes, Linux can return wrong times for a moment, as after [`tivisor pause`](management-api.md).
  - It cannot be saved while a write waits. If you cannot correct the reason, `tivisor reset` or `tivisor terminate` is the only way: the writes are lost, and `tivisor run` ends with 5 after `terminate`. SIGINT and SIGTERM end the VM without asking the guest. Whenever the VM ends while a write waits, a warning says that data can be lost. The warning also comes if the VM ends before the result of `--retry-disks` is known (not if saved data have the newest state of the VM, because the restored VM repeats these writes), or if the guest has reset the disk before the write was repeated successfully. These two alone do not change the exit code. The `ended` event has the same warnings.
  - After a signal, a failed write does not pause the VM any more. If the guest needs that disk to turn its power off, it is only ended after the 30 seconds, or the time of `--shutdown-timeout`.
  - Errors of reads and flushes, and other errors of writes, still go to the guest.
- **With the option `discard`, the guest can give back space that it does not use any more,** for example with `fstrim`. The image then takes less space on the host, but keeps its size. Without it, `fstrim` fails with `the discard operation is not supported`, and the file does not get smaller when the guest deletes files.
  - This also gives back space that you have allocated in advance, for example with `fallocate`. If something else takes it, the host can have no space for a later write of the guest. With `--write-errors pause`, the VM usually waits for you then instead of losing data; see its limits above.
  - The file system or device of the host must support it. Otherwise the space stays allocated, and TiVisor does not warn about it. If it fails for another reason, a warning appears, and the guest gets an I/O error, also with `--write-errors pause`. No data is lost in both cases. **`fstrim` in the guest can report success even then,** so check with `du` on the host whether the image takes less space.
- The files are locked, so two VMs cannot write to the same disk. Several VMs can use the same image if it is read-only for all of them, but not the same block device: TiVisor opens block devices exclusively, because this is how it notices that the host has mounted one. Other programs do not notice this lock, and it may not work between hosts that share a file. Do not mount an image or change it while a VM uses it.

## Network interfaces

`--nic NAME,MAC` adds a virtio-net interface that is connected to the tap interface `NAME` of the host. This can be repeated. There can be 30 disks and network interfaces together, or 29 with `--firmware`.

- The tap must exist and belong to the user. TiVisor does not create it and does not change the network of the host. As root, for example: `ip tuntap add tap0 mode tap user USER vnet_hdr`, and then `ip link set tap0 up`. Connect it to a bridge or give it an address, depending on what the guest should reach.
- `MAC` is the address that the guest gets, for example `52:54:00:12:34:56`. Choose a different one for each interface in the same network. The MTU is the one that the tap has when TiVisor starts.
- `--nic-with mac=MAC,mtu=MTU,fd=N` is for [a tap that is already open](#files-that-are-already-open).
- **TiVisor does not keep a guest from sending with the MAC or IP addresses of others.** Filter that on the host, for example with nftables, if you do not trust the guest.
- **TiVisor does not limit the speed.** The next section shows how the host can do that.

### Limit the speed of a network interface

Without a limit, one guest can use the whole network connection of the host. Set the limit on the tap, as root, with `tc` and `ip` from iproute2. This example is for 100 Mbit/s in each direction:

```
# What the guest receives
tc qdisc replace dev tap0 root tbf rate 100mbit burst 256kb latency 50ms

# What the guest sends goes through a second interface, which has the limit
ip link add tap0-up type ifb
tc qdisc replace dev tap0-up root tbf rate 100mbit burst 256kb latency 50ms
ip link set tap0-up up
tc qdisc add dev tap0 clsact
tc filter add dev tap0 ingress protocol all matchall action mirred egress redirect dev tap0-up
```

- **If you create the tap again, set its limits again before you start the VM.** They are gone with the old tap, and nothing tells you that. The second interface stays, so leave out `ip link add` then. All of this is also gone after a restart of the host. The limits stay while the same tap exists, also if the VM ends, restarts or is restored. A VM that is restored on another host has the limits of the tap there.
- The user of TiVisor cannot change or remove these limits, so they also apply to a guest that has taken over TiVisor.
- For another speed, run the two lines with `tbf` again, with the new `rate` and `burst`. This is possible while the VM runs. Use about 1 MB of `burst` for each Gbit/s, and at least 128 kB. With a much smaller one, the guest can get less than the limit, and nothing at all if it is smaller than one packet.
- For one limit for several interfaces together, send them all through the same second interfaces, one for each direction. For example, `tap0` and `tap1` together, with these commands instead of those above:

  ```
  for together in vm1-up vm1-down; do
      ip link add $together type ifb
      tc qdisc replace dev $together root tbf rate 100mbit burst 256kb latency 50ms
      ip link set $together up
  done
  for tap in tap0 tap1; do
      tc qdisc add dev $tap clsact
      tc filter add dev $tap ingress protocol all matchall action mirred egress redirect dev vm1-up
      tc filter add dev $tap egress protocol all matchall action mirred egress redirect dev vm1-down
  done
  ```
- Do not use `action police` with a `rate` for what the guest sends. It drops packets instead of letting them wait, and TCP then gets much less than the limit: in our test, 25 of 100 Mbit/s with one connection.
- Small packets cost the host more CPU time than their bytes say. To limit the number of packets too, for example to 10,000 per second in each direction, use this instead of the last line above:

  ```
  tc filter add dev tap0 ingress protocol all matchall action police pkts_rate 10000 pkts_burst 1000 conform-exceed drop/pipe action mirred egress redirect dev tap0-up
  tc filter add dev tap0 egress protocol all matchall action police pkts_rate 10000 pkts_burst 1000 conform-exceed drop/ok
  ```

  This does not replace the limit in Mbit/s: Linux can pass up to 64 KiB of a TCP connection as one packet.
- **This does not limit the CPU time.** A guest can still send more than the limit, and the host drops the rest. In our test, TiVisor used about 2 CPUs for that, together with the vCPU. Limit the CPU time of the whole process too, for example with [`CPUQuota=`](systemd.md#limits).
- `tc -s qdisc show dev tap0-up` shows how much has passed and how much was dropped. If you delete the second interface or set it down, the guest cannot send any more. To remove the limits, run `tc qdisc del dev tap0 clsact`, `tc qdisc del dev tap0 root` and `ip link del tap0-up`, in this order.

## Threads

A VM needs this number of threads:

| For | Threads |
|---|---|
| The process itself, with `--api` | 12 |
| Each vCPU | 1 |
| Each disk | 1, and as many as its `io-threads` (8 by default) |
| Each network interface | 2 |
| The random number device, which every VM has | 1 |
| `--variables-with` | 1 |

For example, a VM with 4 vCPUs, 2 disks and 1 network interface needs 12 + 4 + 2 × 9 + 2 + 1 = 37. The largest possible VM needs about 580. Most of them sleep if the guest does nothing.

**If you limit the number of threads, allow more than that,** at least as many more as there are `io-threads`, and one for each network interface: after a restart of the guest, the old ones can take a moment to end. If a thread cannot be created, the VM does not start (exit code 1), or it ends when the guest restarts (exit code 3; with [`--failure-timeout`](management-api.md), it stays for a while, and `tivisor reset` can start it again). The message contains the name of the thread. These limits can be the reason:

- `pids.max` of the cgroup or of one above it. This is `TasksMax=` with systemd and `--pids-limit` with Docker and Podman. Podman has a limit of 2048 by default.
- `RLIMIT_NPROC` (`ulimit -u`), which counts all threads of the user on the host, not only those of this VM.
- `kernel.threads-max` and `kernel.pid_max` for the whole host.

Each thread for a device can use one CPU completely while its device is busy. To limit the CPU time of a VM, limit the whole process, for example with [`CPUQuota=`](systemd.md#limits).

## Identity of the VM

Programs in the guest can read who the VM is, for example cloud-init, `dmidecode` and `/sys/class/dmi/id` (SMBIOS). `--uuid UUID` sets the UUID of the system, and `--system-serial-number TEXT` its serial number, with up to 255 printable ASCII characters and no space at the beginning or the end. Without them, the guest is told that there is none.

- **Give each VM its own UUID, and the same one at every start.** TiVisor does not store it. On its first start, systemd can take the UUID as its machine ID, so two VMs with the same UUID and the same image would have the same machine ID.
- cloud-init can take a UUID that begins with `ec2` for a VM of Amazon EC2, so a warning appears. The same is true if the digits 7 and 8 are `ec` and the digit 5 is `2`, as in `45e12aec-…`, because some programs see the bytes in the other order.
- Do not use secrets here. Programs in the guest can read the values, and so can users of the host, in the list of processes.
- The VM also has a VM Generation ID. When it changes while the guest runs, Linux creates new random seeds, **but only if its kernel has the driver `vmgenid`**. The cloud image of Ubuntu 24.04 does not have it. Each start of `tivisor run` creates a new one, except with an [ownership record](save-restore.md#preventing-that-a-vm-runs-twice), which keeps it as long as nothing was set back. A restart by the guest keeps it too. `tivisor restore` creates a new one, unless you choose `--generation-id keep`.
- **After you have set the disks back, do not rely on the VM Generation ID alone.** It is for systems that store the last one, for example the directory service of Windows Server. Linux does not compare it with that of the last start, with or without the driver. So programs in the guest can use identifiers and counters again that they had already used before you went back. If other systems know these, for example a cluster or a database with replicas, follow the documentation of the program for a restore from a backup.

## RAM

A VM is faster if the host backs its RAM with 2 MiB pages. By default (`--memory-allocation on-demand`), memory is allocated when the guest uses it, and it gets such pages only if the settings of the host in `/sys/kernel/mm/transparent_hugepage/` allow them. `advise` in `shmem_enabled` and `inherit` (the default) in `hugepages-2048kB/shmem_enabled` are recommended. Otherwise a warning appears once, and the VM runs anyway. Only the first 2 MiB are checked. If the state of the pages cannot be read, a different warning says so. With `--memory-allocation prepared`, TiVisor allocates all RAM before the VM starts and combines it to 2 MiB pages, which works with the default settings. It does not work with `deny` in `shmem_enabled`, and with some versions of Linux also not with `never` in `hugepages-2048kB/shmem_enabled`, or with `force` in `shmem_enabled` unless the other setting is `inherit`. In return, every start and restart takes longer, and the VM uses all of its RAM from the beginning. If the memory of the host is fragmented, only a part of the RAM gets such pages, and a warning tells how much. If less memory is available, the VM does not start, or ends with an error when it restarts. This check is only an estimate: if a cgroup has a lower limit, or other processes take the memory at the same time, the kernel can kill the process. If the available memory cannot be read, this is an error too; use `--memory-allocation on-demand` then.

How long `prepared` takes depends on the CPUs and on the free memory of the host. In a test VM with 16 CPUs and enough free memory, it took about 0.1 seconds for each GiB with 8 threads, and 0.3 to 0.4 seconds with one. It was not measured with more than 16 GiB, and it takes longer on a busy host or if the memory is fragmented. TiVisor uses one thread for each 256 MiB, but at most 8, and not more than the CPUs that the process may use, including the limit of its cgroup such as `CPUQuota=`. It only looks at the number of CPUs when the process starts, so a later change of the limit does not change the number of threads for a restart.

**Reserved pages (hugetlb):** `--memory-allocation hugetlb-2m` and `hugetlb-1g` take the RAM from pages of 2 MiB or 1 GiB that the administrator of the host has reserved. Only programs that ask for such pages can take them, and once they are reserved, it does not matter whether the memory is fragmented. The RAM (`--memory-mib`) has to be a multiple of 2 or of 1024. For example, for one VM with 4 GiB, as root:

```sh
echo 4 > /sys/kernel/mm/hugepages/hugepages-1048576kB/nr_hugepages   # hugetlb-1g
echo 2048 > /sys/kernel/mm/hugepages/hugepages-2048kB/nr_hugepages   # or hugetlb-2m
cat /sys/kernel/mm/hugepages/hugepages-*/nr_hugepages                # what the host really has
```

The kernel only reserves as many as it finds, so check the number. This is easiest directly after the host has started. For many pages of 1 GiB, reserve them with the kernel parameters `hugepagesz=1G hugepages=N`. Not every CPU has pages of 1 GiB.

- TiVisor allocates all of the pages before the VM starts. If there are not enough, it ends with an error, and never uses other pages instead.
- A restart of the VM returns the pages and takes them again. If something else has taken them in between, the VM ends with an error. So reserve enough for all VMs together.
- The kernel can add pages when they are needed, if `nr_overcommit_hugepages` is not 0. TiVisor uses them too. But they are not reserved, so a start or restart can fail if the memory is fragmented. If the host may not add enough pages, or has less memory available than they need, TiVisor refuses to start, or ends with an error when it restarts. This is only an estimate, like for `prepared`: if other programs take the memory at the same time, the kernel can kill this process or others, for example another VM. If TiVisor cannot read the numbers in `/sys/kernel/mm/hugepages/`, for example in a container, it cannot check this, and a warning says so. To be safe, reserve all pages and leave `nr_overcommit_hugepages` at 0. Linux 6.12 does not add pages of 1 GiB.
- If the kernel adds pages and `vm.hugetlb_optimize_vmemmap` is 1, it returns their memory slowly after the VM has stopped using them. A restart waits for that if the host has too little other memory, and a message says so after a second. It gives up when less than 16 MiB has returned for 30 seconds, and at the latest after 30 seconds and another 30 for each GiB of RAM. In a test VM, this took up to 9 seconds for each GiB. `tivisor terminate` ends the wait at once, and so does a signal if the guest cannot write to a disk. Otherwise, the first signal gives the guest the [usual time](#signals), although it does not run, and the second one ends the wait.
- With the same setting, the kernel also needs long to add the pages, at a start and at a restart: about 9 seconds for each GiB in the same test VM. **During this time, neither a signal nor `tivisor terminate` can end the VM,** so a service manager may need more time than [usual](#time-until-the-end) before it kills the process. With 5.6 GiB of RAM and little other memory, one restart took about 95 seconds, for the wait and the new pages together. If all pages were reserved before, starts and restarts with 1 and 2 GiB of RAM took less than half a second in the test VM, also with this setting. More RAM was not measured.
- These pages do not count for the memory limit of a cgroup by default, such as `MemoryMax=` of systemd. The limits for them are `hugetlb.2MB.max` and `hugetlb.1GB.max`, and `hugetlb.2MB.rsvd.max` and `hugetlb.1GB.rsvd.max` for the reservation. With a limit that is too low, the VM does not start.
- While TiVisor allocates a page of 1 GiB, a signal has to wait. In a test VM, one page took up to 2.6 seconds. While the kernel looks for memory for all the pages that it adds, a signal has to wait too, and that can take longer.

This was tested in a VM with Linux 6.12 and up to 2 GiB of RAM. The speed was not compared with `prepared`, and neither physical hosts nor several NUMA nodes were tested.

On a host with several NUMA nodes, the kernel chooses the nodes, and the RAM can be on several of them. To keep a VM on one node, limit both its CPUs and its memory from outside, for example with `CPUAffinity=` and `NUMAPolicy=` of systemd. How much this matters for large VMs was not measured.

The argument `--memory-allocation` can still change, like the others.

## Time

The warning `the vCPUs do not share one clock, so the time of the guest can go back` means that KVM cannot give all vCPUs the same clock. This is the case if the host does not use the TSC as its clock, for example because it is a VM itself: `cat /sys/devices/system/clocksource/clocksource0/current_clocksource` shows `tsc` on a suitable host. The VM runs anyway, and Ubuntu 24.04 started, was saved and was restored on such a host. But programs in the guest can fail if they expect that time never goes back, so use such a host only for tests.

If the guest uses `kvm-clock` and turns on a CPU for the first time long after its start, for example because Linux was started with `maxcpus=`, its time can change a little at that moment, and it can also go back. How much depends on the host and on the time since the start, the last reset or the restore: on a physical host with Linux 7.0, it was less than a nanosecond for each second. On virtual hosts with Linux 6.12 and 6.18, for which we chose several frequencies of the TSC, it was up to 79 nanoseconds. On one of these, programs saw the time go back by 26 microseconds when a CPU was turned on 10 minutes after the start. This is not solved. In Linux, `cat /sys/devices/system/clocksource/clocksource0/current_clocksource` shows the clock. There are two ways to avoid the change:

- Use `tsc`. Linux 6.8 chooses it by itself unless the command line says `clocksource=kvm-clock`.
- Let Linux start all CPUs when it boots, so without `maxcpus=`. You can turn them off and on again later.

## Output

The serial port goes to the standard output, and messages of TiVisor go to the standard error. The VM never waits for whoever reads the output. If the reader is too slow, up to 256 KiB wait and the rest is lost. If the output is closed while the VM runs, or a write fails, for example because of a full disk or `ulimit -f`, the VM continues without it. A warning tells how much was lost, and the exit code stays the same. After the VM has ended, the process waits up to 10 seconds for the reader of the serial port. After a signal or `tivisor terminate`, this wait also ends when the reader has taken nothing for 1 second, which TiVisor sees in units of up to 4096 bytes. The process then waits up to 2 seconds for the reader of the messages. If the standard output is already closed when `tivisor` starts (`>&-`), the output disappears without a warning.

### Output on a terminal

The output of a guest is untrusted. On a terminal, control characters and everything outside ASCII are shown like `cat -v` does, for example `^[` for ESC. Tabs and line ends stay, but a carriage return that does not end a line becomes `^M`, so the guest cannot write over a line. Every line of a message of TiVisor begins with `tivisor: `, also each part of a line that is too long and therefore divided, but a guest can print the same text. If both outputs go to the same place, as with `2>&1`, a message begins a new line even if the guest has not ended its own. TiVisor cannot see this if the same terminal was opened under two names, or if another program combines the outputs. If the memory or the stack of the process itself is exhausted, the last message comes from the runtime of the language and has no such prefix. To tell them apart for sure, send the standard error to a file, for example with `2>messages`. Files and pipes get the output unchanged. `| cat` therefore shows it unfiltered on a terminal, so use that only for guests that you trust.

## Inherited descriptors

At the start, `tivisor run` closes every file descriptor that it inherits, except for the standard streams. A file argument can still be exactly `/dev/fd/N` or `/proc/self/fd/N`, as in `--kernel <(command)`; that descriptor is closed after the file is opened, unless it is a standard stream (0 to 2). The socket of `--api-fd N` stays open too. Other paths to an inherited descriptor that is not a standard stream do not work, such as `/dev/fd/N/kernel`, `/proc/thread-self/fd/N`, or a symbolic link to `/dev/fd/N`. For a pipe that is a standard stream, use `/dev/stdin` or the number: with other paths to it, `tivisor` can wait forever. Symbolic links to normal files are fine. A lock that a script holds with an inherited descriptor, for example with `flock 9`, is not kept by `tivisor`, so let the script keep the descriptor open itself until `tivisor` has ended, and do not start `tivisor` with `exec` there. The same is true for `tivisor restore`.

### Files that are already open

A program that starts `tivisor` can open the files itself and pass the descriptors, for example because `tivisor` runs as a user who may not open them. This works for `run` and `restore`:

| What | Argument | Open it for |
|---|---|---|
| Kernel, initramfs, firmware | `/dev/fd/N` as the file | reading |
| Information about the firmware | `--firmware-info /dev/fd/N`. Without this argument, TiVisor does not check the kind of a firmware image that it gets as `/dev/fd/N`, because it does not know where the `.info` file is | reading |
| Disk | `--disk-with OPTIONS,fd=N` instead of `file=FILE`, for example `--disk-with read-only,fd=5` | reading and writing, or only reading with `read-only`. Not with `O_APPEND` |
| Network interface | `--nic-with mac=MAC,mtu=MTU,fd=N`. All three are necessary, and `fd=` is the last | reading and writing. `TUNSETIFF` is already done, with `IFF_TAP`, `IFF_NO_PI` and `IFF_VNET_HDR`. Each tap is only for one network interface |
| [UEFI variables](uefi-variables.md) | `--variables-with fd=N`, or `--variables-with renew-fd=M,fd=N` | connected UNIX sockets of the kind `SOCK_SEQPACKET`. `M` goes to `tivisor-variables keep` |
| Saved VM, only for `restore` | `--saved-with ram-fd=M,state-fd=N` instead of the directory, with the files `ram` and `state`. The order does not matter | only reading. They have to be regular files, and two different ones |

- `N` in `fd=N`, `--api-fd N` and `--saved-with` is at least 3, and no other argument can use the same number, also not as `/dev/fd/N`. Otherwise the exit code is 2. Several files can be the same `/dev/fd/N`. If the descriptor is not open, or is the wrong kind of file, the exit code is 1 and the message has the reason. This only finds mistakes: TiVisor has to trust whoever starts it.
- The kernel, the initramfs and the firmware are always read from the beginning of a normal file, wherever the position of the descriptor is. If `tivisor` may not open the file again, it uses the descriptor itself and does not change its position. A disk as `--disk /dev/fd/N` does not have this, because it is always opened again, so use `fd=N`.
- For a saved VM, the position of the descriptors does not matter either. TiVisor closes both before the guest continues. If the files are exchanged, or from two different saves, `tivisor restore` refuses them with exit code 1 and changes nothing.
- The position of the descriptor of a disk is at the end of the disk after the start, because TiVisor looks for its size there. This does not matter for TiVisor, also not for another attempt, but set the position before you read from the descriptor yourself.
- **TiVisor sets `O_DIRECT` and the lock of a disk, and `O_NONBLOCK` of a tap.** Whoever starts it does not need to. They belong to the open file and not to the descriptor, so every copy of the descriptor has them too, also after a start that has failed. The same descriptors can be used for the next attempt.
- **Close your own descriptors of the disks after the start.** The lock is only released when the last copy is closed, also if `tivisor` has already ended. As long as you keep a copy, nobody else can use the disk. The [ownership record](save-restore.md#preventing-that-a-vm-runs-twice) can say that the VM has stopped then, but the next VM still cannot open the disk. A start with the same open file does work, and for the same reason **the lock does not prevent that you give one open file to two VMs. Both would write to the disk and destroy its content.** Only one start may have it at a time.
- **Open block devices with `O_EXCL`.** This is how the host refuses a device that it has mounted. TiVisor does this for names, but cannot do it later or find out that it is missing.
- Always set `IFF_NO_PI`. TiVisor does not check it. Without it, the VM starts, but its network does not work.
- **The MTU is what you say, and TiVisor does not compare it with the tap.** Take it from the host, for example from `/sys/class/net/tap0/mtu`. If the number is too large, the guest sends packets that the tap or the network behind it can lose, so that small transfers work and large ones hang. If it is too small, larger packets from the network can be lost.
- Two arguments with the same disk are an error, unless both are read-only. So are two with the same tap, but this needs the system call `kcmp`. If the host does not allow it, a warning says that nobody has checked it.
- **Give one tap only to one network interface.** If you open a tap with `IFF_MULTI_QUEUE`, one of its queues works like a normal tap. But if you give two queues of the same tap to two network interfaces, each frame from the network only reaches one of them. TiVisor does not find this mistake.
- `tivisor` still opens `/dev/kvm`, its libraries, and files in `/proc` and `/sys` itself. The ownership record cannot be a descriptor, and neither can the path of `--api`, but there is `--api-fd`.
