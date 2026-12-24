#!/bin/sh
# Fetches the Linux kernel that the boot test uses, from the official Ubuntu package.
#
# The package is only unpacked. None of its scripts run. The result is .tmp/test-kernel/vmlinuz,
# which is not part of the repository.
set -eu

package=linux-image-6.8.0-31-generic_6.8.0-31.31_amd64.deb
# The snapshot service keeps this version after the archive has dropped it.
url=https://snapshot.ubuntu.com/ubuntu/20240501T000000Z/pool/main/l/linux-signed/$package
package_sha256=fd2ed023c84163e62c73d3b7b613a9b004bd31e335641c23d42bd249e489fbe6
kernel=boot/vmlinuz-6.8.0-31-generic
kernel_sha256=cee36e261749483e951c8229eb1aeeb768af6c28f493421a52b3916885ce913f

check() {
    echo "$1  $2" | sha256sum --check --status
}

root=$(cd "$(dirname "$0")/.." && pwd)
target=$root/.tmp/test-kernel/vmlinuz
if [ -f "$target" ] && check "$kernel_sha256" "$target"; then
    echo "already present: $target"
    exit 0
fi

mkdir -p "$root/.tmp/test-kernel"
work=$(mktemp -d "$root/.tmp/fetch-kernel.XXXXXX")
trap 'rm -rf "$work"' EXIT

curl --fail --silent --show-error --location --output "$work/package.deb" "$url"
check "$package_sha256" "$work/package.deb" || {
    echo "error: wrong checksum of $package" >&2
    exit 1
}
mkdir "$work/content"
dpkg-deb --extract "$work/package.deb" "$work/content"
check "$kernel_sha256" "$work/content/$kernel" || {
    echo "error: wrong checksum of $kernel" >&2
    exit 1
}
mv "$work/content/$kernel" "$target"
echo "fetched: $target"
