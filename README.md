# TiVisor

TiVisor is a secure, lightweight VMM for x86 IaaS, built on KVM.

> **Status: early development.** The specification and design are written, and the implementation has just started. The library can boot a Linux kernel with an initramfs on a single vCPU, with output on an interrupt-driven serial port. It can press the guest's power button, and the guest can turn the power off. There are no disks or network devices yet, and no command to start a VM.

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

## Tests

The tests need a host that passes `cargo run -- check`, and a Linux kernel from an official Ubuntu package:

```sh
scripts/fetch-test-kernel.sh   # needs curl and dpkg-deb, stores the kernel in .tmp/
cargo test
```

Without KVM or the kernel, the affected tests fail; they are never skipped.

## License

Apache-2.0. See [`LICENSE`](LICENSE).
