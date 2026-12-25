#!/bin/sh
# Uses the management API with varlinkctl, a program of systemd (255 or newer), and lets it check
# the definitions of the interfaces. `cargo test` skips this, because not every host has it.
#
# It needs what `cargo test` needs. The exit code is 0 only if the test has succeeded.
set -eu

cd "$(dirname "$0")/.."
command -v varlinkctl >/dev/null || {
    echo "error: the command varlinkctl is missing" >&2
    exit 1
}
output=$(cargo test -p tivisor --test api -- --ignored --nocapture varlinkctl) || {
    printf '%s\n' "$output"
    exit 1
}
printf '%s\n' "$output"
# With a wrong name, no test would run, and that would be a success.
case $output in
*"test result: ok. 1 passed"*) ;;
*) exit 1 ;;
esac
