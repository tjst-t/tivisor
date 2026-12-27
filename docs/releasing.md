# Releases

This page is for maintainers.

## Versions

- The version is in `Cargo.toml`, and `tivisor --version` shows it.
- Before 1.0, each release is `0.N.0` if something changes for users, and `0.N.M` if it only corrects defects. [The changelog](../CHANGELOG.md) names every change for which users have to do something.
- **Saved VMs:** a version can only restore a saved VM that has the same format. There is no promise yet that a later version reads older formats. If a release changes a format, or the version of the machine that a guest sees, write that at the top of its section in the changelog.

## The files of a release

```sh
scripts/build-release.sh --test
```

It refuses while the README or the changelog says that the version is not released yet. `--draft` allows this, to try the script. The names of its files contain `draft`.

This creates two files in `.tmp/release/VERSION/`, and publishes nothing:

| File | Content |
|---|---|
| `tivisor-VERSION-x86_64-linux-gnu.tar.gz` | The program, the examples for systemd, the documentation, the scripts for the firmware and for Ubuntu, and all licenses |
| `SHA256SUMS` | The checksum of the archive |

- **The archive does not contain the UEFI firmware.** Users build it with `scripts/build-firmware.sh`. An image that others get would need the licenses of all its parts.
- **The same commit and tools give the same files,** also in another directory of the same host. With the tools of another system, they are different: builds on Ubuntu 24.04 and on Debian 13 were not the same. `BUILD-INFO` in the archive names the tools.
- `scripts/collect-licenses.py` stops if a crate has a new kind of license, or no text of it. Then decide whether TiVisor may contain it.
- The program needs glibc and `libgcc_s.so.1`. `BUILD-INFO` names the oldest glibc whose functions it uses: 2.34 for 0.1.0. The oldest version on which it was run is 2.39 (Ubuntu 24.04), so do not promise that it works with an older one.

## Steps

1. Set the version in `Cargo.toml`, run `cargo build` so that `Cargo.lock` has it too, and write its section in the changelog, with the date instead of `not released yet`. Before the first release, also correct the status at the top of the README. Compare what the README says about tested systems with the results.
2. Run [all tests](testing.md#before-a-release) with this commit.
3. Extract the archive on a fresh host without the repository, and follow the README and [Try TiVisor with Ubuntu](try-ubuntu.md) with it.
4. Push the commit and the tag `vVERSION`, and create the release on GitHub with both files and the section of the changelog.
5. Download both files from there, and run `sha256sum --check SHA256SUMS`.
