#!/bin/sh
# Compares the definitions of VFIO and iommufd in TiVisor with the headers linux/vfio.h and
# linux/iommufd.h. `cargo test` only compares them with fixed values, because not every host has the
# headers and a C compiler.
#
# UAPI_HEADERS=DIR uses the headers of another version of Linux, where DIR contains linux/vfio.h.
# The exit code is 0 only if everything is equal.
set -eu

fail() {
    echo "error: $*" >&2
    exit 1
}
if [ -n "${UAPI_HEADERS-}" ]; then
    # The test runs in another directory.
    UAPI_HEADERS=$(cd "$UAPI_HEADERS" && pwd) || fail "cannot use UAPI_HEADERS"
    export UAPI_HEADERS
    # The compiler would silently use those of the system.
    for header in vfio iommufd; do
        [ -f "$UAPI_HEADERS/linux/$header.h" ] || fail "$UAPI_HEADERS/linux/$header.h is missing"
    done
fi
cd "$(dirname "$0")/.."
command -v cc >/dev/null || fail "the C compiler cc is missing"
echo "headers: ${UAPI_HEADERS:-those of the compiler}, of this version of Linux:"
echo '#include <linux/version.h>
LINUX_VERSION_MAJOR.LINUX_VERSION_PATCHLEVEL.LINUX_VERSION_SUBLEVEL' |
    cc -E -P -x c ${UAPI_HEADERS:+-I "$UAPI_HEADERS"} -
name=vfio::uapi::tests::the_fixed_values_are_those_of_the_uapi_headers
output=$(cargo test -p tivisor --lib -- --ignored --nocapture --exact "$name") || {
    printf '%s\n' "$output"
    exit 1
}
printf '%s\n' "$output"
# With a wrong name, no test would run, and that would be a success.
case $output in
*"test result: ok. 1 passed"*) ;;
*) fail "the test did not run" ;;
esac
