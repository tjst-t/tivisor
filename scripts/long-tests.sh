#!/bin/sh
# Runs the long tests, which `cargo test` skips. Takes about two hours, and
# more on a very busy host.
#
# Without arguments, all of them. Otherwise only these steps, for example
# `scripts/long-tests.sh lib clock`: "lib" (the tests in src/), "variables" (the crate
# tivisor-variables, and its messages in tivisor-common) and the names of the files in crates/tivisor/tests/.
#
# The end shows the exit code and the time of each step, and in how many lines its tests say that they
# could not decide something ("no verdict"). The exit code is 1 if any step failed, but not for these.
# They need what `cargo test` needs, and also the image of `scripts/build-firmware.sh variables`,
# 16 GiB of available memory, and 4 GiB in $TMPDIR or /tmp. The tests that only measure are not
# included, see tests/common/measure.rs. Those that need a tap are in `scripts/tap-tests.sh`, those
# with varlinkctl in `scripts/varlink-tests.sh`, and the one with the headers of Linux in
# `scripts/uapi-tests.sh`.
set -u

cd "$(dirname "$0")/.." || exit 1
tests=crates/tivisor/tests

if [ $# -eq 0 ]; then
    set -- lib variables
    for file in "$tests"/*.rs; do
        case $(basename "$file" .rs) in
        tap) ;;      # `scripts/tap-tests.sh` runs these.
        terminal) ;; # What it ignores are only parts of its normal tests, and fail alone.
        *) set -- "$@" "$(basename "$file" .rs)" ;;
        esac
    done
else
    for step in "$@"; do
        case $step in
        lib | variables) ;;
        *)
            [ -f "$tests/$step.rs" ] || {
                echo "error: there is no step $step" >&2
                exit 2
            }
            ;;
        esac
    done
fi

# Optimized, but with the checks of a debug build. Those for overflows have a setting of their own.
cargo_with_checks() {
    command=$1
    shift
    cargo "$command" --release --config profile.release.debug-assertions=true \
        --config profile.release.overflow-checks=true "$@"
}

run() {
    package=$1
    shift
    cargo_with_checks test -p "$package" "$@" -- \
        --ignored --nocapture --test-threads=1 --skip host_tap --skip varlinkctl \
        --skip uapi_headers
}

# Without the checks, the tests would succeed and say less than they seem to.
echo "=== are the checks in the build?"
output=$(run tivisor --lib the_long_tests_check_overflows 2>&1)
case $output in
*"test result: ok. 1 passed"*) ;;
*)
    printf '%s\n' "$output" >&2
    echo "error: the build does not work, or it does not check overflows" >&2
    exit 1
    ;;
esac

work=$(mktemp -d) || exit 1
trap 'rm -f "$work/log" "$work/code"; rmdir "$work"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

results=
failed=0
for step in "$@"; do
    echo "=== $step, load average $(cut -d ' ' -f 1-3 /proc/loadavg)"
    start=$(date +%s)
    echo 1 >"$work/code"
    {
        case $step in
        lib) run tivisor --lib --bins ;;
        variables)
            run tivisor-variables --lib && run tivisor-common --test variables &&
                # The tests of both programs together use this one.
                cargo_with_checks build -p tivisor --bins &&
                run tivisor-variables --test with_tivisor
            ;;
        *) run tivisor --test "$step" ;;
        esac
        echo $? >"$work/code"
    } 2>&1 | tee "$work/log"
    code=$(cat "$work/code")
    [ "$code" -eq 0 ] || failed=1
    results="$results$(printf '%-20s exit code %3d, %5d s, no verdict: %d' "$step" "$code" \
        $(($(date +%s) - start)) "$(grep -c "no verdict" "$work/log")")
"
done

echo "=== results, load average $(cut -d ' ' -f 1-3 /proc/loadavg)"
printf '%s' "$results"
exit $failed
