#!/bin/sh
# Saves VMs with the programs of the releases, and continues them with the one of this source. So it
# shows that users can update TiVisor and then restore their saved VMs.
#
#   scripts/release-compat.sh                        with each release in the table below
#   scripts/release-compat.sh --new PROGRAM          the same, but continues with this `tivisor`
#   scripts/release-compat.sh --old PROGRAM [--new PROGRAM]    instead of the releases
#
# `--without-network`, as the last argument, leaves out the network interfaces.
#
# Each program saves four VMs with Linux: started with a kernel and with UEFI firmware, and each of
# them once with disks and once with a network interface. The new program continues them, starts them
# again, and saves and restores them once more. Takes about a minute for each release.
#
# Needs what `cargo test` and `scripts/tap-tests.sh` need, and curl for the releases. The network
# interfaces need a host that allows user namespaces. On others, use `--without-network`, which says
# NOT TESTED at the end. The exit code is 0 only if everything that was asked for has been tested and
# works.
set -eu

# The releases whose saved VMs this version must restore: all from the series before this one, and
# from this one (docs/releasing.md). Each line has the version, and the SHA-256 of
# tivisor-VERSION-x86_64-linux-gnu.tar.gz from SHA256SUMS.
releases='
0.1.0 b41f095e80c8af4e74302920ea8408f02144e5588741ef532ceb834513dbd7d4
'
url=${RELEASES_URL:-https://github.com/tjst-t/tivisor/releases/download}

fail() {
    echo "error: $*" >&2
    exit 1
}

old=
new=
network=yes
while [ $# -gt 0 ]; do
    if [ "$*" = --without-network ]; then
        network=
        break
    fi
    [ $# -ge 2 ] || fail "$1 needs a program"
    [ -x "$2" ] && [ -f "$2" ] || fail "there is no program $2"
    program=$(cd "$(dirname "$2")" && pwd)/$(basename "$2")
    case $1 in
    --old) old=$program ;;
    --new) new=$program ;;
    *) fail "the only arguments can be --old PROGRAM, --new PROGRAM, and then --without-network" ;;
    esac
    shift 2
done
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root/crates/tivisor"
[ -n "$old" ] || [ -n "$(echo $releases)" ] ||
    fail "there is no release in the table of this script yet. Use --old PROGRAM"
[ -z "$network" ] || unshare --user --map-current-user --keep-caps --net true 2>/dev/null ||
    fail "this host allows no user namespaces, so the network interfaces cannot be tested. \
Use --without-network for the rest"

# Also builds the new program, and the tests of both files.
programs=$(cargo test --no-run --test release_compat --test tap 2>&1 | tee /dev/stderr |
    sed -n 's/^ *Executable .*(\(.*\))$/\1/p')
path_of() {
    path=$(printf '%s\n' "$programs" | grep "/$1-[0-9a-f]*\$") || fail "the tests cannot be built"
    case $path in
    /*) echo "$path" ;;
    *) echo "$root/$path" ;;
    esac
}
commands=$(path_of release_compat)
tap=$(path_of tap)
[ -z "$new" ] || export TIVISOR_NEW_PROGRAM="$new"

try() {
    export TIVISOR_OLD_PROGRAM="$1"
    echo "=== $("$1" --version), $1"
    "$commands" --nocapture --test-threads=1
    [ -n "$network" ] || return 0
    # Only the first move is from the old program.
    TAP_TEST=data_goes_on_after_each_move TIVISOR_STRESS_MOVES=3 \
        unshare --user --map-current-user --keep-caps --net \
        "$root/scripts/tap-tests.sh" --in-namespace user "$(id -u)" "$(id -g)" "$tap"
}

end() {
    [ -n "$network" ] || echo "=== NOT TESTED: network interfaces"
    echo "=== All VMs that were tested continue"
    exit 0
}

if [ -n "$old" ]; then
    try "$old"
    end
fi
mkdir -p "$root/.tmp/releases"
echo "$releases" | while read -r version sum; do
    [ -n "$version" ] || continue
    name=tivisor-$version-x86_64-linux-gnu
    archive=$root/.tmp/releases/$name.tar.gz
    [ -f "$archive" ] ||
        curl --fail --location --no-progress-meter -o "$archive.part" "$url/v$version/$name.tar.gz"
    [ -f "$archive" ] || mv "$archive.part" "$archive"
    # Also if it was already there.
    echo "$sum  $archive" | sha256sum --check --quiet || fail "$archive is not the one of the table. If the download was wrong, delete it"
    work=$(mktemp -d "$root/.tmp/releases/program.XXXXXX")
    trap 'rm -rf "$work"' EXIT
    tar -xz -C "$work" -f "$archive" --strip-components=1 "$name/bin/tivisor"
    try "$work/bin/tivisor" </dev/null
    rm -rf "$work"
done
end
