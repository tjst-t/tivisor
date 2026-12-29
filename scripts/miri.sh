#!/bin/sh
# Without arguments, only checks that the unit tests compile as for Miri. This needs no Miri.
# Otherwise runs those with one of the arguments in their name, slowly.
set -eu

cd "$(dirname "$0")/.."
if [ $# -eq 0 ]; then
    # Its own directory, or `cargo test` would have to build everything again.
    # Without the tests that Miri cannot run, some code has no user.
    for package in tivisor-common tivisor; do
        RUSTFLAGS="--cfg miri -A unused" CARGO_TARGET_DIR=target/miri-check \
            cargo check --quiet --package "$package" --lib --profile test
    done
    echo "the code for Miri compiles"
    exit
fi
# The tests need the time and the files of the host.
MIRIFLAGS="-Zmiri-disable-isolation" exec cargo +nightly miri test --package tivisor --lib -- "$@"
