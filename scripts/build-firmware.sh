#!/bin/sh
# Builds the UEFI firmware (OVMF, a part of EDK II) for the VMs, from the official source.
# The result is in .tmp/firmware. It is not part of the repository, and neither is the source.
# If the image of this version of the script is already there, nothing is built. To build it again,
# delete it.
#
#   scripts/build-firmware.sh             OVMF.fd, the firmware for `tivisor run --firmware`
#   scripts/build-firmware.sh variables   OVMF-variables.fd, which keeps the UEFI variables outside
#                                         of the guest. No version of TiVisor can start it yet
#
# Next to each image, a file with the same name and .info at the end tells its kind, the version of
# the source, the options and the SHA-256 (06-variable-service.md, 10.1). It is there to notice a
# wrong image. It has no signature, so it does not show whether somebody has changed the image.
#
# The first run downloads about 120 MB from github.com to .tmp/firmware-source, and compares the
# source and its submodules with their commit IDs. A build takes some minutes, and 1.5 GB in
# /var/tmp. An empty directory stays there, and after an interrupted build also its files, until the
# next run. The script changes nothing else, and installs nothing: it lists what is missing.
# Settings in the environment:
#   JOBS  how many processes the build runs at the same time, by default one for each CPU, up to 16
#
# The same source, tools and path always result in the same image. In one of three places, a
# different path changed the image, so the build always happens in /var/tmp/tivisor-firmware, one
# at a time. With other versions of the tools, the image is different, and the script says so.
#
# Before you give the image to others, read docs/uefi.md: it contains software with several
# licenses.
set -eu
unset CDPATH

case $# in
0) kind=plain ;;
*) kind=$* ;;
esac
[ $# -eq 0 ] || [ "$kind" = variables ] || {
    echo "error: the only possible argument is: variables" >&2
    exit 1
}

# The release edk2-stable202611. If you change it, the calculation of the PCI windows for the
# firmware (S-F4 in docs/spec/03-firmware-boot/01-behavior.md) must be verified again. TiVisor has a
# list of the versions and options that were tested with variables: crates/tivisor/src/firmware/info.rs
commit=556dcfb466e9f05affeaff881d738807f8156d3c
url=https://github.com/tianocore/edk2
# The options of the build.
# - RELEASE: without the messages and checks for debugging.
# - SECURE_BOOT_ENABLE: without it, the firmware stores its variables in a file NvVars on the disk
#   of the guest. This does NOT protect the guest with Secure Boot: there are no keys in the image,
#   so it also starts programs without a signature, and the variables are lost at every restart.
# - NETWORK_ISCSI_ENABLE: TiVisor does not offer to start from iSCSI. With it, the same build had
#   two different results.
# - PcdConOutColumn, PcdConOutRow: text screens of 80x25 characters. Otherwise the firmware chooses
#   240x56, because the serial port cannot tell the size of the terminal. The menus of the firmware
#   and of GRUB are then unreadable on most terminals.
# QEMU_PV_VARS, for variables outside of the guest, and TPM2_ENABLE are off, which is the default,
# because TiVisor does not have these devices yet. The firmware would stop without the first one.
# They are only on in the image for these variables, see below.
options="-D SECURE_BOOT_ENABLE=TRUE -D NETWORK_ISCSI_ENABLE=FALSE \
    --pcd gEfiMdeModulePkgTokenSpaceGuid.PcdConOutColumn=80 \
    --pcd gEfiMdeModulePkgTokenSpaceGuid.PcdConOutRow=25"
# The result with these tools. After every change that can change the image, also in the commands
# below, set the new one: `record` uses it to notice images of older versions of this script.
expected=9845251ca7f2418f3162b6e4d5885e17214c364669ce13d663ef92476bb583a9
expected_tools="\
gcc (Ubuntu 13.3.0-6ubuntu2~24.04.2) 13.3.0
GNU ld (GNU Binutils for Ubuntu) 2.42
GNU objcopy (GNU Binutils for Ubuntu) 2.42
NASM version 2.16.01
ASL+ Optimizing Compiler/Disassembler version 20230628
Python 3.12.3"
name=OVMF
if [ "$kind" = variables ]; then
    # What S-F1 says. The variables need QEMU_PV_VARS. The support for a TPM 2.0 is there because a
    # later change of the image would change the measurements of the boot. TiVisor has no TPM yet.
    # SMM_REQUIRE would override QEMU_PV_VARS.
    options="$options -D QEMU_PV_VARS=TRUE -D TPM2_ENABLE=TRUE -D TPM1_ENABLE=FALSE \
        -D SMM_REQUIRE=FALSE -D STANDALONE_MM_ENABLE=FALSE"
    expected=b439654cc6a51c637b84eb72345c5b94397d73bbfd7643f422fe4eaed96bc66d
    name=OVMF-variables
fi
size=4194304

fail() {
    echo "error: $*" >&2
    exit 1
}

missing=
for tool in bash cmp env flock g++ gcc git iasl ld make nasm objcopy python3 sha256sum; do
    command -v "$tool" >/dev/null || missing="$missing $tool"
done
# A header for the tools of the build.
echo '#include <uuid/uuid.h>' | gcc -E - >/dev/null 2>&1 || missing="$missing uuid/uuid.h"
[ -z "$missing" ] || fail "these are missing:$missing
On Debian and Ubuntu, they are in: sudo apt-get install build-essential git acpica-tools nasm python3 uuid-dev"

tools=$(
    gcc --version | head -n 1
    ld --version | head -n 1
    objcopy --version | head -n 1
    nasm -v | sed 's/ compiled on .*//'
    iasl -v | grep version
    python3 --version
)
echo "$tools"

root=$(cd "$(dirname "$0")/.." && pwd)
target=$root/.tmp/firmware
image=$target/$name.fd
info=$image.info
# The first image had these names before there was a second one.
case $kind in
plain) built=$target/built log=$target/build.log ;;
*) built=$target/built-$kind log=$target/build-$kind.log ;;
esac
store=$root/.tmp/firmware-source
build=/var/tmp/tivisor-firmware
jobs=${JOBS:-$(nproc)}
[ -n "${JOBS-}" ] || [ "$jobs" -le 16 ] || jobs=16
umask 022
mkdir -p "$target"

# Other users can write to /var/tmp too, so the directory must belong to this one.
mkdir -m 700 "$build" 2>/dev/null || :
[ -d "$build" ] && [ ! -L "$build" ] && [ -O "$build" ] ||
    fail "$build is not a directory of this user. The path is part of the image, so it cannot change.
If it belongs to another user, ask that user to delete it"
chmod 700 "$build"
# The main processes of the build inherit the lock, so it also covers them if a signal ends only
# this shell.
exec 9<"$build"
flock --nonblock 9 || {
    echo "Waiting for another build in $build"
    flock 9
}

is_expected() {
    echo "$expected  $1" | sha256sum --check --status 2>/dev/null
}
clean() {
    rm -rf "$build/edk2" "$build/home" "$build/index"
}
clean
# With other tools, the image is not the expected one. So this file tells which source, options and
# result the last build had, and the expected image of the script that built it.
record() {
    echo "$commit"
    echo "$options"
    echo "$expected"
    sha256sum <"$image"
}
# Prints the information about an image. Only for one that is known to be from this source and these
# options. crates/tivisor/src/firmware/info.rs reads it.
# Arguments: the file with the image.
describe() {
    hash=$(sha256sum <"$1") || return
    echo "tivisor-firmware-info 1"
    echo "kind $kind"
    echo "edk2 $commit"
    # shellcheck disable=SC2086 # leaves one space between the options
    echo options $options
    echo "sha256 ${hash%% *}"
}
if is_expected "$image" ||
    { [ -f "$image" ] && [ "$(record)" = "$(cat "$built" 2>/dev/null)" ]; }; then
    # An image can be copied without the information. All bytes count, as for TiVisor.
    describe "$image" >"$target/partial-info"
    if cmp -s "$target/partial-info" "$info"; then
        rm -f "$target/partial-info"
    else
        mv "$target/partial-info" "$info"
    fi
    echo "already present: $image"
    exit
fi
# If this build fails, the tests must not use an image from an older version of this script. The
# information is always the first to go and the last to come, so whenever the script stops, it does
# not stand next to another image.
rm -f "$info"
rm -f "$image"
trap clean EXIT
trap 'exit 130' INT

# The source. One repository without files has the commits of EDK II and of all submodules. Git
# calculates the IDs from the content when it downloads them, and `fsck` does that again now.
# shellcheck disable=SC2046 # several names
unset $(git rev-parse --local-env-vars)
export GIT_NO_REPLACE_OBJECTS=1
[ -d "$store" ] || git init --quiet --bare --object-format=sha1 --template= "$store"
# Arguments: the ID of the commit, its repository.
fetch() {
    git --git-dir="$store" cat-file -e "$1^{commit}" 2>/dev/null && return
    echo "Downloading $1 from $2"
    git --git-dir="$store" fetch --quiet --no-tags --no-auto-gc --depth 1 "$2" "$1" ||
        fail "cannot download the source. If the network works, delete $store and repeat this"
    [ "$(git --git-dir="$store" rev-parse FETCH_HEAD)" = "$1" ] || fail "wrong commit from $2"
    # Keeps the commit.
    git --git-dir="$store" update-ref "refs/tivisor/$1" "$1"
}
fetch "$commit" "$url"
# The commit of EDK II contains the paths and commit IDs of the submodules. Their own submodules
# are not necessary for the firmware.
modules=$(git --git-dir="$store" ls-tree -r "$commit" | sed -n 's/^160000 commit \([^\t]*\)\t/\1 /p')
[ -n "$modules" ] || fail "the source has no submodules"
# Without this, `fsck` prints a notice.
git --git-dir="$store" update-ref --no-deref HEAD "$commit"
echo "$modules" | while read -r id path; do
    address=$(git --git-dir="$store" config --blob "$commit:.gitmodules" "submodule.$path.url") ||
        fail "there is no URL for the submodule $path"
    fetch "$id" "$address"
done
echo "Checking the source"
git --git-dir="$store" fsck --no-dangling --no-progress ||
    fail "the source is damaged. Delete $store and repeat this"
# Settings and attributes of the user could change the files, for example the ends of the lines, so
# this uses neither the environment nor the home directory of the user.
# Arguments: the ID of the commit, the directory.
extract() {
    mkdir -p "$2"
    rm -f "$build/index"
    env -i PATH="$PATH" HOME="$build/home" GIT_CONFIG_NOSYSTEM=1 GIT_ATTR_NOSYSTEM=1 \
        GIT_NO_REPLACE_OBJECTS=1 GIT_INDEX_FILE="$build/index" \
        git --git-dir="$store" --work-tree="$2" checkout --quiet "$1" -- "$2"
}
mkdir "$build/home"
extract "$commit" "$build/edk2"
echo "$modules" | while read -r id path; do
    extract "$id" "$build/edk2/$path"
done

echo "Building in $build with $jobs jobs, see $log"
# Without the environment of the user, because the build uses many variables. `edksetup.sh` would
# take arguments of this shell as its own, so there are none.
# shellcheck disable=SC2016 # for the other shell
env -i PATH="$PATH" HOME="$build/home" LC_ALL=C jobs="$jobs" options="$options" \
    bash -c '
        cd "$0" && . ./edksetup.sh && make -C BaseTools -j "$jobs" &&
            build -a X64 -t GCC -b RELEASE -p OvmfPkg/OvmfPkgX64.dsc -n "$jobs" $options
    ' "$build/edk2" </dev/null >"$log" 2>&1 || {
    tail -n 30 "$log" >&2
    fail "the build failed, see $log"
}
result=$build/edk2/Build/OvmfX64/RELEASE_GCC/FV/OVMF.fd
[ "$(stat -c %s "$result")" -eq "$size" ] || fail "the image does not have $size bytes"
cp "$result" "$target/partial"
describe "$target/partial" >"$target/partial-info"
mv "$target/partial" "$image"
mv "$target/partial-info" "$info"
record >"$built"

echo "built: $image"
sha256sum "$image" | cut -d ' ' -f 1
# Only a warning, also with the same versions, because the list of the tools is not complete. The
# source was checked before.
is_expected "$image" || {
    echo "warning: you can use this image, but it is not identical to the one that was tested:"
    echo "$expected"
    if [ "$tools" = "$expected_tools" ]; then
        echo "The versions of the tools are the same, so something else is different."
    else
        echo "This is normal with other versions of the tools. The tested image was built with:"
        echo "$expected_tools"
    fi
} >&2
