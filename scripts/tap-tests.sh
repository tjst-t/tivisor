#!/bin/sh
# Runs the tests that need real tap devices. `cargo test` skips them, because creating a tap
# needs a permission.
#
# The taps are in a new network namespace, which ends with this script. Nothing changes in the
# network of the host. The script uses a user namespace if the host allows that. Otherwise it
# uses sudo, after saying so, and only to create the namespace and the taps. The tests are built
# before that, and run without any privileges.
#
# They need what `cargo test` needs, and also the commands ip, tc, unshare and setpriv. The exit
# code is 0 only if tests have run and all of them have succeeded.
#
# `scripts/tap-tests.sh --measure ROUNDS [--only LOAD] NAME=PROGRAM...` runs no tests. It measures a
# VM with two interfaces instead, with each of these programs `tivisor` in turn, which takes about a
# minute for each program and round. Build the load first, see `scripts/measure-io.py`. The results
# are added to `.tmp/measure-two-nics.jsonl`. `--only` measures the loads with this text, for example
# "net 10.0.0.1:5001 tcp-down 65536 2".
set -eu

fail() {
    echo "error: $*" >&2
    exit 1
}

# The part in the namespace. Arguments: how to drop the privileges ("user" or "root"), the IDs of
# the user and the group, and the programs with the tests.
if [ "${1-}" = --in-namespace ]; then
    kind=$2
    user=$3
    group=$4
    shift 4
    # Make sure that this is not the network of the host.
    [ "$(ip -o link show | wc -l)" -eq 1 ] || fail "the namespace is not new"
    for tap in tap0 tap1 tap2 tap3 tap4; do
        ip tuntap add "$tap" mode tap user "$user" vnet_hdr
        # Without this, the host sends frames of its own.
        ip link set "$tap" addrgenmode none
    done
    # The host itself is the other side.
    ip address add 10.0.0.1/24 dev tap0
    ip link set tap0 up
    if [ "$1" = --measure ]; then
        ip tuntap add tap5 mode tap user "$user" vnet_hdr
        ip link set tap5 addrgenmode none
        ip address add 10.0.1.1/24 dev tap5
        ip link set tap5 up
    fi
    # The test has both sides of these.
    connect() {
        ip link add "$1" type bridge stp_state 0 forward_delay 0 mcast_snooping 0
        ip link set "$1" addrgenmode none
        ip link set "$2" mtu 9000 master "$1" up
        ip link set "$3" mtu 9000 master "$1" up
        ip link set "$1" up
    }
    connect bridge0 tap1 tap2
    connect bridge1 tap3 tap4
    # A frame of 9000 bytes takes about 1 ms here.
    tc qdisc add dev tap4 root tbf rate 80mbit burst 20k limit 10m
    ip link set lo up
    # Interfaces that must be refused.
    ip tuntap add tun0 mode tun user "$user"
    ip tuntap add others mode tap user 0 vnet_hdr

    set -- --user-of-tests "$@"
    if [ "$kind" = root ]; then
        exec setpriv --reuid "$user" --regid "$group" --clear-groups --inh-caps=-all \
            --ambient-caps=-all --bounding-set=-all --no-new-privs "$0" "$@"
    fi
    exec setpriv --inh-caps=-all --ambient-caps=-all --bounding-set=-all --no-new-privs "$0" "$@"
fi

# The part without privileges. Arguments: the programs. `scripts/release-compat.sh` runs only the tests
# with the name $TAP_TEST.
if [ "${1-}" = --user-of-tests ]; then
    shift
    [ "$(id -u)" -ne 0 ] || fail "the tests must not run as root"
    grep -q '^CapEff:[[:space:]]*0*$' /proc/self/status || fail "there are capabilities left"
    ! ip link add dummy0 type dummy 2>/dev/null || fail "the network can still be changed"
    if [ "$1" = --measure ]; then
        rounds=$2
        shift 2
        only=
        if [ "$1" = --only ]; then
            only=$2
            shift 2
        fi
        cd "$(dirname "$0")/.."
        while [ "$rounds" -gt 0 ]; do
            for program in "$@"; do
                scripts/measure-io.py nic --nics 2 --label "${program%%=*}" --repeat 1 --seconds 5 \
                    --program "${program#*=}" --output .tmp/measure-two-nics.jsonl \
                    ${only:+--only "$only"}
            done
            rounds=$((rounds - 1))
        done
        exit 0
    fi
    failed=0
    for program in "$@"; do
        output=$(mktemp)
        code=0
        "$program" --ignored --nocapture --test-threads=1 "${TAP_TEST:-host_tap}" >"$output" 2>&1 || code=$?
        cat "$output"
        # With a wrong name, no test would run, and that would be a success.
        grep -q '^test result: ok\. [1-9][0-9]* passed' "$output" || failed=1
        [ "$code" -eq 0 ] || failed=1
        rm -f "$output"
    done
    exit $failed
fi

usage="the only arguments are --measure ROUNDS [--only LOAD] NAME=PROGRAM..."
if [ $# -ne 0 ]; then
    [ "$1" = --measure ] && [ $# -ge 3 ] && [ "$2" -gt 0 ] || fail "$usage"
    skip=2
    if [ "$3" = --only ]; then
        [ $# -ge 5 ] || fail "$usage"
        skip=4
    fi
    programs=0
    for argument in "$@"; do
        programs=$((programs + 1))
        [ "$programs" -gt "$skip" ] || continue
        case $argument in
        ?*=/*) [ -x "${argument#*=}" ] || fail "there is no program ${argument#*=}" ;;
        *) fail "$usage, with the whole path" ;;
        esac
    done
fi
script=$(cd "$(dirname "$0")" && pwd)/$(basename "$0")
cd "$(dirname "$script")/../crates/tivisor"
[ "$(id -u)" -ne 0 ] || fail "run this as a normal user"
for command in ip tc unshare setpriv; do
    command -v "$command" >/dev/null || fail "the command $command is missing"
done

# Prints the paths of the programs.
programs() {
    cargo test --no-run --lib --test tap 2>&1 | tee /dev/stderr |
        sed -n 's/^ *Executable .*(\(.*\))$/\1/p'
}
root=$(cd ../.. && pwd)
if [ $# -eq 0 ]; then
    paths=$(programs)
    # The library and the file `tests/tap.rs`.
    [ "$(printf '%s\n' "$paths" | grep -c .)" -eq 2 ] || fail "the tests cannot be built"
    set --
    for path in $paths; do
        case $path in
        /*) ;;
        *) path=$root/$path ;;
        esac
        [ -x "$path" ] || fail "there is no program $path"
        set -- "$@" "$path"
    done
fi

if unshare --user --map-current-user --keep-caps --net true 2>/dev/null; then
    exec unshare --user --map-current-user --keep-caps --net \
        "$script" --in-namespace user "$(id -u)" "$(id -g)" "$@"
fi
echo "This host allows no user namespaces, so this uses sudo to create a network namespace."
exec sudo -n unshare --net "$script" --in-namespace root "$(id -u)" "$(id -g)" "$@"
