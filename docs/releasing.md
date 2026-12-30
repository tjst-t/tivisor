# Releases

This page is for maintainers.

## Versions

- The version is in `Cargo.toml`, and `tivisor --version` shows it.
- Before 1.0, each release is `0.N.0` if something changes for users, and `0.N.M` if it only corrects defects. [The changelog](../CHANGELOG.md) names every change for which users have to do something.
- **Saved VMs:** every version 0.N and 0.(N+1) can restore what a version 0.N has saved that was released before it. The dates in the changelog show the order, so each section needs its date. [Chapter 1.3 of the format](spec/01-vm-execution/04-saved-state.md) (Japanese) has the whole promise and what follows from it.
- A release `0.N.M` keeps the formats and the types of machines as they are. If that is not possible, for example to correct a security defect, the changelog says so at the top of its section. The promise still holds.
- Before a type of machine is removed, the changelog of the series before announces it, with the words of the test, such as `machine 1 of version 3`. The test `removed_machines_were_announced` looks for them.

## The files of a release

```sh
scripts/build-release.sh --test
```

It refuses while the README or the changelog says that the version is not released yet, or while the [files for later versions](#steps) are missing. `--draft` allows this, to try the script. The names of its files contain `draft`.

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

1. Set the version in `Cargo.toml`, run `cargo build` so that `Cargo.lock` has it too, and write its section in the changelog, with the date instead of `not released yet`. If the release takes until another day, correct the date. Compare what the README says about tested systems with the results. Before the first release, the version is already right, and the README needs this:
   - In the status at the top, remove that there is no release yet, and that the format of saved VMs can still change. The arguments and the management API can.
   - In "Get TiVisor", make "release" in `With the archive of a release` a link to `https://github.com/tjst-t/tivisor/releases`.
2. Copy the description of what this version saves, and commit it: `cp -r crates/tivisor/tests/saved_formats/current crates/tivisor/tests/saved_formats/VERSION`. From then on, `cargo test` fails if a later change would make these saved VMs unreadable. Never change or remove this copy after the release: `scripts/build-release.sh` compares the copies of earlier releases with their tags, so it needs all tags (`git fetch --tags`).
3. Run [all tests](testing.md#before-a-release) with this commit. From the second release on, this includes `scripts/release-compat.sh`.
4. Extract the archive on a fresh host without the repository, and follow the README and [Try TiVisor with Ubuntu](try-ubuntu.md) with it, exactly as they are written. Type nothing that they do not say, and write down where that does not work. A VM with the cloud image of Debian 13 and nested virtualization is enough. Do the same with the source. The new commit is not on GitHub yet, so let `git clone` take it from a file, and compare `git log -1` with the commit of the release:

   ```sh
   git branch release-test HEAD && git bundle create tivisor.bundle release-test   # in the repository
   git clone -b release-test tivisor.bundle tivisor   # on the fresh host, instead of the line in the README
   ```
5. Push the commit and the tag `vVERSION`, each by its name. **Never use `git push --tags` or `--mirror`:** the repository can have other tags and branches that are not for the public. Check with `git ls-remote` that only `main` and the tags of releases are there. Then create the release on GitHub with both files and the section of the changelog.
6. Download both files from there, and run `sha256sum --check SHA256SUMS`.
7. Add the version and the checksum of the archive to the table `releases` in `scripts/release-compat.sh`, and run it. `cargo test` fails if this was forgotten when the version in `Cargo.toml` changes. It downloads the release, saves VMs with it, and continues them with the current source.
8. **When the next series begins** (`Cargo.toml` changes from 0.N to 0.(N+1)), remove the versions of 0.(N-1) from that table and from `crates/tivisor/tests/saved_formats/`, and the code that only reads these.
