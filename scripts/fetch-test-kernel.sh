#!/bin/sh
# Fetches the Linux kernel that the boot tests use, and its drivers for virtio-rng and the VM
# Generation ID, from the official Ubuntu packages.
#
# The packages are only unpacked. None of their scripts run. The results are vmlinuz,
# virtio-rng.ko.zst and vmgenid.ko.zst in .tmp/test-kernel, which are not part of the
# repository.
set -eu

version=6.8.0-31
# The snapshot service keeps this version after the archive has dropped it.
pool=https://snapshot.ubuntu.com/ubuntu/20240501T000000Z/pool/main/l

check() {
    echo "$1  $2" | sha256sum --check --status
}

root=$(cd "$(dirname "$0")/.." && pwd)
target=$root/.tmp/test-kernel
mkdir -p "$target"
work=$(mktemp -d "$root/.tmp/fetch-kernel.XXXXXX")
trap 'rm -rf "$work"' EXIT

# Arguments: name of the result, its checksum, its path in the package, URL of the package,
# checksum of the package.
fetch() {
    if [ -f "$target/$1" ] && check "$2" "$target/$1"; then
        echo "already present: $target/$1"
        return
    fi
    curl --fail --silent --show-error --location --output "$work/package.deb" "$4"
    check "$5" "$work/package.deb" || {
        echo "error: wrong checksum of $4" >&2
        exit 1
    }
    rm -rf "$work/content"
    mkdir "$work/content"
    dpkg-deb --extract "$work/package.deb" "$work/content"
    check "$2" "$work/content/$3" || {
        echo "error: wrong checksum of $3" >&2
        exit 1
    }
    mv "$work/content/$3" "$target/$1"
    echo "fetched: $target/$1"
}

fetch vmlinuz \
    cee36e261749483e951c8229eb1aeeb768af6c28f493421a52b3916885ce913f \
    "boot/vmlinuz-$version-generic" \
    "$pool/linux-signed/linux-image-$version-generic_$version.31_amd64.deb" \
    fd2ed023c84163e62c73d3b7b613a9b004bd31e335641c23d42bd249e489fbe6
fetch virtio-rng.ko.zst \
    9614c2255e119a2db0737f62a630c23feca0b05eceeaab02ee60c3d9114a1217 \
    "lib/modules/$version-generic/kernel/drivers/char/hw_random/virtio-rng.ko.zst" \
    "$pool/linux/linux-modules-${version}-generic_$version.31_amd64.deb" \
    3f17f2c279257eb50e40da44390bdf8272c440ca078831c348773d1314b5c2fe
fetch vmgenid.ko.zst \
    5414d94803ff9879ef1842c2c4fb9dd48dafaa8283bfdfa22aede5cdd69d706f \
    "lib/modules/$version-generic/kernel/drivers/virt/vmgenid.ko.zst" \
    "$pool/linux/linux-modules-extra-${version}-generic_$version.31_amd64.deb" \
    8880451586278da0522a178ad54e940328447d80f47393a0e46185e1dd9dd879
