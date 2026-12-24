# TiVisor

TiVisor is a secure, lightweight VMM for x86 IaaS, built on KVM.

> **Status: early development.** The specification and design are written, and the implementation is in its first stage. The command `tivisor run` boots a Linux kernel with an initramfs on up to 255 vCPUs and shows its serial output. The guest can restart and turn the power off. There are no disks, network devices or serial input yet.

The name combines Ti (titanium — strong and light) with *hypervisor*. It is unrelated to the ARM research hypervisor "T-Visor".

## Goals

- **x86-64 VMs for IaaS**, with the legacy device support real guest OSes need: ACPI-based Linux and Windows Server, and Windows 11 with Secure Boot and TPM 2.0.
- **Secure and small.** No SMM emulation; UEFI variables are managed outside the guest; a minimal, auditable device model.
- **Modern.** Written in Rust, directly on KVM (`kvm-ioctls`, `kvm-bindings`). Host Linux 6.12 or newer.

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

## Roadmap

1. **VM execution** — a minimal VMM that creates a vCPU and memory with KVM and boots a Linux kernel to serial output, then interrupts, timers, and the device basics.
2. **Firmware and boot** — UEFI (OVMF) without SMM, host-managed variables, Secure Boot, TPM 2.0.
3. **Devices, storage, networking**, then the management API and the host daemon.

See [`docs/plan/index.html`](docs/plan/index.html) for the implementation plan (Japanese).

## Running a VM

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
| 0 | The guest turned the power off |
| 1 | The VM could not start, for example because a file is not a kernel |
| 2 | The command line of `tivisor` is wrong |
| 3 | The VM started, but could not continue. Also after a defect of `tivisor` itself (a panic), at any time |
| 130, 143 | SIGINT or SIGTERM ended the VM |

- **Signals:** SIGINT (Ctrl-C) and SIGTERM end the VM at once. The guest is not asked, so it cannot save anything. This is only acceptable while there are no disks, and will change with them. A signal while the process already ends makes it exit without waiting any longer for the VM or for the reader of the output. The exit code is then still the result of the VM, if there is one, and the reason of a failure still appears if somebody reads it within a second. If a part of the VM fails only after the guest has turned the power off, the exit code is 3, or 0 if a signal ended the process before.
- **Devices:** the VM has a serial port and a virtio-rng for random numbers. There are no disks and no network yet.
- **Restart:** when the guest restarts, the VM starts again in the same process.
- **RAM:** a VM is faster if the host backs its RAM with 2 MiB pages. By default (`--memory-allocation on-demand`), memory is allocated when the guest uses it, and it gets such pages only if the settings of the host in `/sys/kernel/mm/transparent_hugepage/` allow them. `advise` in `shmem_enabled` and `inherit` (the default) in `hugepages-2048kB/shmem_enabled` are recommended. Otherwise a warning appears once, and the VM runs anyway. Only the first 2 MiB are checked. If the state of the pages cannot be read, a different warning says so. With `--memory-allocation prepared`, TiVisor allocates all RAM first and then combines it to 2 MiB pages, which works with the default settings. It does not work with `deny` in `shmem_enabled`, and with some versions of Linux also not with `never` in `hugepages-2048kB/shmem_enabled`, or with `force` in `shmem_enabled` unless the other setting is `inherit`. In return, every start and restart takes longer, and the VM uses all of its RAM from the beginning. On a busy host, a restart typically took 2 seconds with 1 GiB of RAM and 7 seconds with 4 GiB, and at most 4.2 and 12 seconds. If the memory of the host is fragmented, only a part of the RAM gets such pages, and a warning tells how much. If less memory is available, the VM does not start, or ends with an error when it restarts. This check is only an estimate: if a cgroup has a lower limit, or other processes take the memory at the same time, the kernel can kill the process. If the available memory cannot be read, the check is skipped with a warning. This argument can still change, like the others.
- **Output:** the serial port goes to the standard output, and messages of TiVisor go to the standard error. The VM never waits for whoever reads the output. If the reader is too slow, up to 256 KiB wait and the rest is lost. If the output is closed while the VM runs, or a write fails, for example because of a full disk or `ulimit -f`, the VM continues without it. A warning tells how much was lost, and the exit code stays the same. After the VM has ended, the process waits up to 10 seconds for the reader of the serial port, and then up to 2 seconds for the reader of the messages. If the standard output is already closed when `tivisor` starts (`>&-`), the output disappears without a warning.
- **Terminals:** the output of a guest is untrusted. On a terminal, control characters and everything outside ASCII are shown like `cat -v` does, for example `^[` for ESC. Tabs and line ends stay, but a carriage return that does not end a line becomes `^M`, so the guest cannot write over a line. Every line of a message of TiVisor begins with `tivisor: `, also each part of a line that is too long and therefore divided, but a guest can print the same text. If both outputs go to the same place, as with `2>&1`, a message begins a new line even if the guest has not ended its own. TiVisor cannot see this if the same terminal was opened under two names, or if another program combines the outputs. If the memory or the stack of the process itself is exhausted, the last message comes from the runtime of the language and has no such prefix. To tell them apart for sure, send the standard error to a file, for example with `2>messages`. Files and pipes get the output unchanged. `| cat` therefore shows it unfiltered on a terminal, so use that only for guests that you trust.

## Tests

The tests need a host that passes `cargo run -- check`, and a Linux kernel from an official Ubuntu package:

```sh
scripts/fetch-test-kernel.sh   # needs curl and dpkg-deb, stores the kernel and a driver in .tmp/
cargo test
```

Without KVM or the kernel, the affected tests fail; they are never skipped.

## License

Apache-2.0. See [`LICENSE`](LICENSE).
