# Security

TiVisor is new. Nobody outside of the project has reviewed its security, and it was only tested on [a few hosts](README.md#what-was-tested). Do not use it yet for guests that you do not trust.

## Report a vulnerability

**Do not write about it in a public issue, a pull request or a discussion.** Use [the private form on GitHub](https://github.com/tjst-t/tivisor/security/advisories/new). Only the maintainers can read it.

Please write:

- the version (`tivisor --version`) or the commit, the kernel of the host and the model of its CPU
- what an attacker needs, for example root in the guest, and what they get
- how to repeat it, if you know that

This is a small project, so it does not promise a time for an answer. When there is a correction, a security advisory on GitHub describes the problem, and names you if you want that.

## Versions

Only the newest release gets corrections. There are no corrections for older ones.

## What TiVisor protects

TiVisor does not trust the guest, also not its kernel, its disks and what arrives from the network. It assumes that a guest can take over the process of its VM. **That process must then not get to the host, to other VMs or to their data.** The process gives up most of its rights before the guest runs. [Units for systemd](docs/systemd.md) add a user for each VM and limits for memory and CPU time.

Please report, for example:

- a guest that can run code in the process of its VM, or that can read its memory
- a way out of the restrictions of this process
- a guest that can read or change anything of the host or of another VM
- a program in the guest that gets rights in the guest because a device of TiVisor behaves wrongly
- a user of the host who can use the management API or read the memory of a VM of another user
- files of a saved VM, a kernel, firmware or a disk that let somebody take over the process

## What it does not protect

These are known limits, not vulnerabilities:

- **The VM itself, after its guest has taken over the process.** The process can read and write its memory and disks.
- **Against the administrator of the host.** There is no support for SEV-SNP or TDX.
- **Against secrets that leak through a shared CPU,** for example its caches. That needs updates of the CPU and the kernel, and VMs that do not share cores.
- **Against bugs of the kernel of the host, of KVM, and of the CPU.** Please report these to their developers.
- **Other programs of the same user.** Use a different user for each VM.
- **The network.** A guest can send with the addresses of others, if the host does not filter that.
- **Secure Boot.** It does not work yet: the guest starts programs without a signature.
- **A guest that uses all of the resources that it got.** Set limits, for example with systemd.
- **Changed files of a saved VM.** `tivisor restore` must survive them, but it cannot tell whether somebody has changed the content of the memory.
- `--isolation off`, which is only for finding the reason of a problem.

[The document about threats](docs/spec/05-isolation/01-threats.md) (Japanese) has all details.
